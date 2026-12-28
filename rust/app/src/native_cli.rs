use clap::{Arg, ArgAction, ArgMatches, Command};
use musicdl_core::{
    error::{Error, Result},
    prompts::PromptPort,
    safety::{clean_text, expand_path, redact},
};
use musicdl_engine::{DownloadFlags, LocalPlaylistRequest, MusicDL, doctor::doctor};
use musicdl_library::{
    devices::{ExportOptions, execute_export, plan_export},
    library::{Corrections, available_tracks},
    path_text,
};
use musicdl_ui::{CliPrompts, Tab, launch_dashboard};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashSet,
    ffi::OsString,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub type AppFactory = Arc<dyn Fn() -> Result<Arc<MusicDL>> + Send + Sync>;

fn flag(name: &'static str) -> Arg {
    Arg::new(name).long(name).action(ArgAction::SetTrue)
}
fn positional(name: &'static str, required: bool) -> Arg {
    Arg::new(name).required(required)
}
fn many(name: &'static str, required: bool) -> Arg {
    Arg::new(name)
        .required(required)
        .num_args(if required { 1.. } else { 0.. })
}
fn value(name: &'static str) -> Arg {
    Arg::new(name).long(name)
}
fn yes() -> Arg {
    flag("yes").short('y')
}
fn command(name: &'static str) -> Command {
    Command::new(name).args_override_self(true)
}
fn format_arg() -> Arg {
    value("format")
        .short('f')
        .value_parser(["mp3", "m4a", "opus", "flac", "original"])
}
fn spotify_track_list_arg() -> Arg {
    value("spotify-track-list")
        .value_name("FILE")
        .value_parser(clap::value_parser!(PathBuf))
        .help("Read ordered Spotify track links or Artist - Title [| m:ss [| Album]] rows")
}
fn download_options(command: Command) -> Command {
    command
        .arg(flag("single"))
        .arg(flag("playlist"))
        .arg(yes())
        .arg(format_arg())
        .arg(flag("queue-only"))
        .arg(
            value("local-playlist")
                .num_args(0..=1)
                .default_missing_value(""),
        )
        .arg(flag("edit-metadata"))
        .arg(
            value("out")
                .value_name("DIRECTORY")
                .value_parser(clap::value_parser!(PathBuf))
                .help("Set the output root for this download"),
        )
        .arg(spotify_track_list_arg())
}

pub fn cli() -> Command {
    download_options(command("musicdl").bin_name("musicdl").version(env!("CARGO_PKG_VERSION"))
        .about("Universal music downloader and independent library manager. Download only content you are authorized to save.")
        .args_conflicts_with_subcommands(true).arg(many("input", false)))
        .subcommand(download_options(command("download").about("Resolve URLs, preview collections and download selected audio").arg(many("urls", true).value_name("URL"))))
        .subcommand(command("resolve").about("Inspect provider metadata without downloading").arg(positional("url", true)).arg(spotify_track_list_arg()))
        .subcommand(command("search").about("Search by song title and artist").arg(many("query", true)).arg(flag("json")).arg(flag("download")))
        .subcommand(command("queue").about("Show and manage the persistent queue").arg(flag("json"))
            .subcommand(command("run")).subcommand(command("cancel").arg(positional("id", true)))
            .subcommand(command("retry").arg(positional("id", true)).arg(flag("queue-only"))))
        .subcommand(command("library").about("Browse, import, inspect and organize music").arg(many("query", false)).arg(flag("json"))
            .subcommand(command("scan").arg(many("directories", false)))
            .subcommand(command("import").arg(positional("location", true)).arg(flag("copy")))
            .subcommand(command("inspect").arg(positional("id", true)))
            .subcommand(command("convert").arg(positional("id", true)).arg(format_arg().required(true)).arg(value("output").required(true)))
            .subcommand(command("duplicates")).subcommand(command("missing"))
            .subcommand(command("edit").arg(positional("id", true)).arg(value("title")).arg(value("artist")).arg(value("album")).arg(flag("write-tags")).arg(yes()))
            .subcommand(command("organize").arg(positional("destination", true)).arg(value("structure").value_parser(["flat", "artist-album"]).default_value("artist-album")).arg(flag("apply")))
            .subcommand(command("export").arg(positional("file", true))))
        .subcommand(command("playlists").about("Manage ordered local playlists")
            .subcommand(command("create").arg(positional("name", true)))
            .subcommand(command("show").arg(positional("playlist", true)))
            .subcommand(command("rename").arg(positional("playlist", true)).arg(positional("name", true)))
            .subcommand(command("delete").arg(positional("playlist", true)).arg(yes()))
            .subcommand(command("add").arg(positional("playlist", true)).arg(many("ids", true)))
            .subcommand(command("remove").arg(positional("playlist", true)).arg(many("ids", true)))
            .subcommand(command("reorder").arg(positional("playlist", true)).arg(many("ids", true)))
            .subcommand(command("import").arg(positional("file", true)).arg(value("name")))
            .subcommand(command("export").arg(positional("playlist", true)).arg(positional("file", true)).arg(flag("absolute"))))
        .subcommand(command("export").about("Preview or execute a music/device copy; source audio is retained")
            .arg(positional("destination", true)).arg(value("device").value_parser(["folder", "canary3ds"]).default_value("folder"))
            .arg(value("playlist")).arg(yes()))
        .subcommand(command("history").arg(flag("json")))
        .subcommand(command("config").about("Show and manage settings")
            .subcommand(command("path")).subcommand(command("set").arg(positional("key", true)).arg(positional("value", true))))
        .subcommand(command("doctor").about("Check official tools, encoders and Deno").arg(flag("json")))
        .subcommand(command("update").about("Install the latest stable MusicDL release"))
        .subcommand(command("uninstall").about("Remove the managed MusicDL installation")
            .arg(flag("purge").help("Require confirmation to delete MusicDL data and uninstall")))
        .subcommand(command("setup").about("Install/check the isolated media tools and register MusicDL")
            .arg(flag("check")).arg(flag("dry-run")).arg(flag("no-system"))
            .arg(flag("bundled").hide(true).requires("release").conflicts_with_all(["check", "dry-run"]))
            .arg(flag("release").conflicts_with("root")).arg(value("root")))
        .after_help("Examples:\n  musicdl 'https://www.youtube.com/watch?v=VIDEO_ID&list=PLAYLIST_ID'\n  musicdl download 'URL' --single\n  musicdl download 'PLAYLIST_URL' --playlist --yes --local-playlist\n  musicdl library import ~/Music\n  musicdl export /Volumes/SDCARD --device canary3ds --playlist Favorites\n\nMusicDL matches Spotify recordings against YouTube.\nQuote URLs containing &. No DRM or authentication restrictions are bypassed.")
}

fn text(matches: &ArgMatches, key: &str) -> String {
    matches.get_one::<String>(key).cloned().unwrap_or_default()
}
fn optional(matches: &ArgMatches, key: &str) -> Option<String> {
    matches.get_one::<String>(key).cloned()
}
fn list(matches: &ArgMatches, key: &str) -> Vec<String> {
    matches
        .get_many::<String>(key)
        .map(|values| values.cloned().collect())
        .unwrap_or_default()
}
fn enabled(matches: &ArgMatches, key: &str) -> bool {
    matches.get_flag(key)
}

fn print(value: &str) -> Result<()> {
    let text = value
        .split('\n')
        .map(clean_text)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}

fn clean_json(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(values) => {
            for value in values {
                clean_json(value);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                clean_json(value);
            }
        }
        _ => (),
    }
}

fn json(value: &impl Serialize) -> Result<()> {
    let mut value = serde_json::to_value(value)?;
    clean_json(&mut value);
    musicdl_core::json::legacy_number_spelling(&mut value);
    print(&serde_json::to_string_pretty(&value)?)
}

fn history_time(epoch_ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(epoch_ms) * 1_000_000)
        .map(|date| {
            let month = u8::from(date.month());
            let hour = (date.hour() + 11) % 12 + 1;
            let meridiem = if date.hour() < 12 { "AM" } else { "PM" };
            format!(
                "{month}/{}/{}, {hour}:{:02}:{:02} {meridiem}",
                date.day(),
                date.year(),
                date.minute(),
                date.second()
            )
        })
        .unwrap_or_else(|_| "Invalid date".to_owned())
}

fn download_flags(matches: &ArgMatches) -> DownloadFlags {
    DownloadFlags {
        single: enabled(matches, "single"),
        playlist: enabled(matches, "playlist"),
        yes: enabled(matches, "yes"),
        format: optional(matches, "format"),
        out: matches.get_one::<PathBuf>("out").cloned(),
        edit_metadata: enabled(matches, "edit-metadata"),
        spotify_track_list: matches.get_one::<PathBuf>("spotify-track-list").cloned(),
        local_playlist: optional(matches, "local-playlist").map(|value| {
            if value.is_empty() {
                LocalPlaylistRequest::Auto
            } else {
                LocalPlaylistRequest::Named(value)
            }
        }),
    }
}

pub async fn run(argv: Vec<OsString>) -> u8 {
    run_with(argv, Arc::new(MusicDL::open)).await
}

pub async fn run_with(argv: Vec<OsString>, factory: AppFactory) -> u8 {
    report_fallbacks();
    let argv = match legacy_parent_options(argv) {
        Ok(argv) => argv,
        Err(error) => {
            let _ = error.print();
            return 1;
        }
    };
    let matches = match cli().try_get_matches_from(argv) {
        Ok(matches) => matches,
        Err(error) => {
            let informational = matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            if error.kind() == clap::error::ErrorKind::DisplayVersion {
                println!("{}", env!("CARGO_PKG_VERSION"));
            } else {
                let _ = error.print();
            }
            return if informational { 0 } else { 1 };
        }
    };
    let maintenance = match matches.subcommand() {
        Some(("setup", options)) => Some(crate::setup::run(options).await),
        Some(("update", _)) => {
            Some(musicdl_setup::release::update(env!("CARGO_PKG_VERSION")).await)
        }
        Some(("uninstall", options)) => Some(
            musicdl_setup::uninstall::run(env!("CARGO_PKG_VERSION"), options.get_flag("purge"))
                .await,
        ),
        _ => None,
    };
    if let Some(result) = maintenance {
        return match result {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("MusicDL: {}", redact(&error.message));
                1
            }
        };
    }
    let _installation = match musicdl_setup::release::session_lock(env!("CARGO_PKG_VERSION")) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("MusicDL: {}", redact(&error.message));
            return 1;
        }
    };
    let app = match factory() {
        Ok(app) => app,
        Err(error) => {
            eprintln!("MusicDL: {}", redact(&error.message));
            return 1;
        }
    };
    let prompts = Arc::new(CliPrompts::new().with_cancel(app.operations.clone()));
    let interrupt_app = app.clone();
    let interrupted = Arc::new(AtomicBool::new(false));
    let signal_received = interrupted.clone();
    let interrupt = tokio::spawn(async move {
        wait_interrupt().await;
        signal_received.store(true, Ordering::Release);
        interrupt_app.operations.cancel();
        interrupt_app.cancel_input();
    });
    let result = dispatch(&app, prompts, &matches).await;
    interrupt.abort();
    let cancelled = interrupted.load(Ordering::Acquire);
    let closed = app.close().await;
    let result = match result {
        Ok(code) => closed.map(|_| code),
        Err(error) => Err(error),
    };
    match result {
        Ok(code) if !cancelled => code,
        Ok(_) => 130,
        Err(error) if error.is_cancelled() || cancelled => 130,
        Err(error) => {
            eprintln!("MusicDL: {}", redact(&error.message));
            1
        }
    }
}

async fn wait_interrupt() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn download(
    app: &Arc<MusicDL>,
    prompts: Arc<dyn PromptPort>,
    input: &str,
    options: &ArgMatches,
) -> Result<u8> {
    let selected = app
        .download_input(input, download_flags(options), prompts)
        .await?;
    if enabled(options, "queue-only") {
        print("Saved. Run musicdl or musicdl queue run to process the queue.")?;
    } else if selected.added != 0 {
        return run_queue(app).await;
    }
    Ok(0)
}

async fn run_queue(app: &Arc<MusicDL>) -> Result<u8> {
    let initial: HashSet<_> = app
        .store
        .jobs()?
        .into_iter()
        .filter(|job| {
            matches!(
                job.status.as_str(),
                "queued" | "retrying" | "downloading" | "processing"
            )
        })
        .map(|job| job.id)
        .collect();
    let pending_playlists: HashSet<_> = app
        .store
        .pending_download_playlists()?
        .into_iter()
        .map(|batch| batch.id)
        .collect();
    app.manager.start().await?;
    let result = {
        let drain = app.manager.drain(app.operations.clone());
        tokio::pin!(drain);
        let mut ticker = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                result = &mut drain => break result,
                _ = ticker.tick() => {
                    if std::io::stderr().is_terminal() {
                        let jobs = app.store.jobs()?;
                        let mut line = jobs.iter().filter(|job| matches!(job.status.as_str(), "downloading"|"processing"))
                            .map(|job| {
                                let title = job.track.title.chars().take(28).collect::<String>();
                                let progress = job.progress.as_ref();
                                let percent = progress.and_then(|progress| progress.percent).map(|value| format!("{value:.0}")).unwrap_or_else(|| "…".into());
                                let speed = progress.and_then(|progress| progress.speed).filter(|speed| *speed > 0.0)
                                    .map(|speed| format!(" {:.1} MB/s", speed / 1_048_576.0)).unwrap_or_default();
                                let eta = progress.and_then(|progress| progress.eta).map(|eta| format!(" ETA {:.0}s", eta.ceil())).unwrap_or_default();
                                format!("{title} {percent}%{speed}{eta}")
                            })
                            .collect::<Vec<_>>().join(" · ");
                        let skipped = jobs.iter().filter(|job| initial.contains(&job.id) && job.status == "skipped").count();
                        if skipped != 0 {
                            if !line.is_empty() { line.push_str(" · "); }
                            line.push_str(&format!("{skipped} skipped"));
                        }
                        if !line.is_empty() { eprint!("\r\x1b[2K{}", clean_text(&line)); }
                    }
                }
            }
        }
    };
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[2K");
    }
    app.manager.stop().await?;
    result?;
    let jobs = app
        .store
        .jobs()?
        .into_iter()
        .filter(|job| initial.contains(&job.id))
        .collect::<Vec<_>>();
    for job in jobs
        .iter()
        .filter(|job| matches!(job.status.as_str(), "completed" | "failed" | "skipped"))
    {
        print(&format!(
            "{} {}{}{}",
            match job.status.as_str() {
                "completed" => "✓",
                "skipped" => "↷ Skipped",
                _ => "✗",
            },
            job.track.title,
            if job.status == "completed" {
                job.output_path
                    .as_ref()
                    .map(|path| format!(" → {path}"))
                    .unwrap_or_default()
            } else {
                String::new()
            },
            if job.status == "failed" {
                format!(": {}", job.error.as_deref().unwrap_or("Unknown error"))
            } else {
                String::new()
            }
        ))?;
    }
    let mut export_failed = false;
    for batch in app
        .store
        .download_playlists()?
        .into_iter()
        .filter(|batch| pending_playlists.contains(&batch.id))
    {
        export_failed |= batch.status == "failed";
        if let Some(error) = batch.error {
            print(&format!("Playlist {}: {error}", batch.name))?;
        }
    }
    Ok(u8::from(
        export_failed || jobs.iter().any(|job| job.status == "failed"),
    ))
}

#[doc(hidden)]
pub fn report_fallbacks() {
    // The native CLI has no original-language execution path. Creating the empty
    // counter lets rust-anything distinguish zero fallbacks from missing telemetry.
    if let Some(path) = std::env::var_os("RUST_ANYTHING_FALLBACK_LOG") {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let _ = options.open(path);
    }
}

fn legacy_parent_options(argv: Vec<OsString>) -> std::result::Result<Vec<OsString>, clap::Error> {
    let named_commands = [
        "resolve",
        "search",
        "queue",
        "library",
        "playlists",
        "export",
        "history",
        "config",
        "doctor",
        "setup",
        "update",
        "uninstall",
        "help",
    ];
    let mut remaining = vec![argv.first().cloned().unwrap_or_else(|| "musicdl".into())];
    let mut parent = vec![OsString::from("musicdl")];
    let mut index = 1;
    while index < argv.len() {
        let word = argv[index].to_string_lossy();
        if word == "--" {
            remaining.extend_from_slice(&argv[index..]);
            break;
        }
        if remaining.len() == 1 && named_commands.contains(&word.as_ref()) {
            // Once a named command owns the arguments, its options must reach Clap.
            remaining.extend_from_slice(&argv[index..]);
            break;
        }
        let long = word.split_once('=').map(|(name, _)| name).unwrap_or(&word);
        let boolean = matches!(
            long,
            "--single" | "--playlist" | "--yes" | "-y" | "--queue-only" | "--edit-metadata"
        );
        let format = matches!(long, "--format" | "-f") || word.starts_with("-f") && word.len() > 2;
        let local = long == "--local-playlist";
        if boolean || format || local {
            parent.push(argv[index].clone());
            if !word.contains('=')
                && (word == "--format" || word == "-f" || local)
                && index + 1 < argv.len()
                && (format || !argv[index + 1].to_string_lossy().starts_with('-'))
            {
                index += 1;
                parent.push(argv[index].clone());
            }
        } else {
            remaining.push(argv[index].clone());
        }
        index += 1;
    }
    if parent.len() > 1 {
        download_options(command("musicdl")).try_get_matches_from(parent.clone())?;
        let sub = remaining.get(1).and_then(|word| word.to_str());
        if sub.is_none_or(|word| !named_commands.contains(&word)) {
            let insertion = remaining
                .iter()
                .position(|word| word == "--")
                .unwrap_or(remaining.len());
            remaining.splice(insertion..insertion, parent.into_iter().skip(1));
        }
    }
    Ok(remaining)
}

fn find_job(app: &MusicDL, input: &str) -> Result<String> {
    let matches = app
        .store
        .jobs()?
        .into_iter()
        .filter(|job| job.id.starts_with(input))
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(Error::new(
            "NOT_FOUND",
            if matches.is_empty() {
                "Queue job not found."
            } else {
                "Job ID prefix is ambiguous."
            },
        ));
    }
    Ok(matches[0].id.clone())
}

fn track_id(app: &MusicDL, input: &str) -> Result<String> {
    let matches = app
        .store
        .library("")?
        .into_iter()
        .filter(|track| track.id.starts_with(input))
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(Error::new("NOT_FOUND", "Use a unique library track ID."));
    }
    Ok(matches[0].id.clone())
}

fn playlist_id(app: &MusicDL, input: &str) -> Result<String> {
    let matches = app
        .store
        .playlists()?
        .into_iter()
        .filter(|playlist| playlist.id.starts_with(input) || playlist.name == input)
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(Error::new("NOT_FOUND", "Use a unique playlist ID or name."));
    }
    Ok(matches[0].id.clone())
}

async fn dispatch(
    app: &Arc<MusicDL>,
    prompts: Arc<CliPrompts>,
    matches: &ArgMatches,
) -> Result<u8> {
    let Some((name, options)) = matches.subcommand() else {
        let input = list(matches, "input");
        if !input.is_empty() {
            return download(app, prompts, &input.join(" "), matches).await;
        }
        if matches.contains_id("spotify-track-list") {
            return Err(Error::new(
                "INVALID_INPUT",
                "Use --spotify-track-list with a Spotify playlist URL.",
            ));
        }
        if prompts.interactive() {
            launch_dashboard(
                app.clone(),
                Tab::Downloads,
                musicdl_setup::release::available(env!("CARGO_PKG_VERSION")),
            )
            .await?;
        } else {
            cli().print_long_help()?;
            println!();
        }
        return Ok(0);
    };
    match name {
        "download" => {
            return download(app, prompts, &download_urls(options), options).await;
        }
        "resolve" => {
            let reporter = prompts.clone();
            json(
                &app.resolver
                    .resolve_with_track_list(
                        &text(options, "url"),
                        options
                            .get_one::<PathBuf>("spotify-track-list")
                            .map(PathBuf::as_path),
                        app.operations.clone(),
                        Some(Arc::new(move |progress| reporter.metadata(progress))),
                    )
                    .await?,
            )?;
        }
        "search" => {
            let query = list(options, "query").join(" ");
            if enabled(options, "download") {
                let selected = app
                    .download_input(&query, DownloadFlags::default(), prompts)
                    .await?;
                if selected.added != 0 {
                    return run_queue(app).await;
                }
            } else {
                let tracks = app.resolver.search(&query, app.operations.clone()).await?;
                if enabled(options, "json") {
                    json(&tracks)?;
                } else {
                    for (index, track) in tracks.iter().enumerate() {
                        print(&format!(
                            "{}. {}{}\n   {}",
                            index + 1,
                            track.title,
                            track
                                .artist
                                .as_ref()
                                .map(|artist| format!(" — {artist}"))
                                .unwrap_or_default(),
                            track.url
                        ))?;
                    }
                }
            }
        }
        "queue" => match options.subcommand() {
            Some(("run", _)) => return run_queue(app).await,
            Some(("cancel", args)) => {
                let id = find_job(app, &text(args, "id"))?;
                let job = app
                    .store
                    .job(&id)?
                    .ok_or_else(|| Error::new("NOT_FOUND", "Queue job not found."))?;
                app.manager.cancel(&id).await?;
                print(&format!("Cancellation requested: {}", job.track.title))?;
            }
            Some(("retry", args)) => {
                app.manager.retry(&find_job(app, &text(args, "id"))?)?;
                if !enabled(args, "queue-only") {
                    return run_queue(app).await;
                }
            }
            _ => {
                let jobs = app.store.jobs()?;
                if enabled(options, "json") {
                    json(&jobs)?;
                } else if jobs.is_empty() {
                    print("Queue is empty.")?;
                } else {
                    for job in jobs {
                        print(&format!(
                            "{}  {:11} {}{}",
                            job.id.chars().take(8).collect::<String>(),
                            job.status,
                            job.track.title,
                            job.error
                                .map(|error| format!(" · {error}"))
                                .unwrap_or_default()
                        ))?;
                    }
                }
            }
        },
        "library" => return library_command(app, prompts, options).await,
        "playlists" => return playlists_command(app, prompts, options).await,
        "export" => {
            let id = optional(options, "playlist")
                .map(|name| playlist_id(app, &name))
                .transpose()?;
            let tracks = if let Some(id) = &id {
                app.store.playlist_tracks(id)?
            } else {
                app.store.library("")?
            };
            if tracks.is_empty() {
                return Err(Error::new("SELECTION", "No tracks selected for export."));
            }
            let playlist = id
                .as_ref()
                .map(|id| app.playlists.require(id).map(|playlist| playlist.name))
                .transpose()?
                .unwrap_or_else(|| "MusicDL".into());
            let plan = plan_export(
                &tracks,
                Path::new(&text(options, "destination")),
                ExportOptions {
                    kind: text(options, "device"),
                    playlist_name: Some(playlist),
                },
            )?;
            json(
                &serde_json::json!({"files":plan.entries,"playlist":plan.playlist_path,"count":tracks.len()}),
            )?;
            if enabled(options, "yes")
                || prompts.interactive()
                    && prompts
                        .confirm(
                            &format!("Copy {} tracks using this export plan?", tracks.len()),
                            false,
                        )
                        .await?
            {
                execute_export(&plan).await?;
                print("Export completed. Audio and embedded artwork were copied.")?;
            } else {
                print("Preview only. Add --yes to copy these files.")?;
            }
        }
        "history" => {
            let entries = app.store.history(100)?;
            if enabled(options, "json") {
                json(&entries)?;
            } else {
                for entry in entries {
                    print(&format!(
                        "{}  {:10} {}{}",
                        history_time(entry.created_at),
                        entry.status,
                        entry.title,
                        if entry.message.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", entry.message)
                        }
                    ))?;
                }
            }
        }
        "config" => match options.subcommand() {
            Some(("path", _)) => print(&path_text(&app.paths.settings))?,
            Some(("set", args)) => {
                let key = text(args, "key");
                let raw = text(args, "value");
                let parsed: Value = if key == "discordApplicationId" {
                    Value::String(raw)
                } else {
                    serde_json::from_str(&raw).unwrap_or(Value::String(raw))
                };
                let mut patch = serde_json::Map::new();
                if let Some(tool) = key.strip_prefix("tools.") {
                    if !["ytdlp", "ffmpeg", "ffprobe"].contains(&tool) || !parsed.is_string() {
                        return Err(Error::new(
                            "CONFIG",
                            "Use tools.ytdlp, tools.ffmpeg or tools.ffprobe with an executable path.",
                        ));
                    }
                    let mut tools = serde_json::to_value(app.settings()?.tools)?;
                    tools
                        .as_object_mut()
                        .ok_or_else(|| Error::new("CONFIG", "Invalid tool settings."))?
                        .insert(tool.into(), parsed);
                    patch.insert("tools".into(), tools);
                } else {
                    if !matches!(
                        key.as_str(),
                        "tuning"
                            | "discordApplicationId"
                            | "discordPresence"
                            | "trackTransition"
                            | "crossfadeSeconds"
                    ) && (key == "__proto__"
                        || serde_json::to_value(app.settings()?)?.get(&key).is_none())
                    {
                        return Err(Error::new("CONFIG", "Unknown setting."));
                    }
                    patch.insert(key, parsed);
                }
                app.update_config(Value::Object(patch))?;
                print("Settings saved.")?;
            }
            _ => {
                json(&app.settings()?)?;
                print(&format!("Configuration: {}", app.paths.settings.display()))?;
            }
        },
        "doctor" => {
            let checks = doctor(app.runner.clone(), &app.settings()?, app.operations.clone()).await;
            if enabled(options, "json") {
                let mut media_checks = checks
                    .iter()
                    .filter(|check| check.name != "deno")
                    .cloned()
                    .collect::<Vec<_>>();
                if let Some(deno) = checks
                    .iter()
                    .find(|check| check.name == "deno" && !check.ok)
                    && let Some(ytdlp) = media_checks
                        .iter_mut()
                        .find(|check| check.name == "ytdlp" && check.ok)
                {
                    ytdlp.ok = false;
                    ytdlp.detail = format!("Deno: {}", deno.detail);
                }
                json(&media_checks)?;
            } else {
                print(&format!(
                    "MusicDL {} · Rust · {}/{}",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ))?;
                for item in &checks {
                    print(&format!(
                        "{} {}: {}",
                        if item.ok { "✓" } else { "✗" },
                        item.name,
                        item.detail
                    ))?;
                }
                print(&format!("State: {}", app.paths.state.display()))?;
                print(if checks.iter().all(|item| item.ok) {
                    "All required tools and encoders are available."
                } else {
                    "Missing tools: rerun install.sh or install.ps1, or musicdl setup; configured tool paths are retained."
                })?;
            }
            return Ok(u8::from(checks.iter().any(|item| !item.ok)));
        }
        _ => return Err(Error::new("INVALID_ARGUMENT", "Unknown command.")),
    }
    Ok(0)
}

fn download_urls(options: &ArgMatches) -> String {
    list(options, "urls").join(" ")
}

async fn library_command(
    app: &Arc<MusicDL>,
    prompts: Arc<CliPrompts>,
    options: &ArgMatches,
) -> Result<u8> {
    match options.subcommand() {
        Some(("scan", args)) => {
            let mut locations = list(args, "directories");
            let config = app.settings()?;
            if locations.is_empty() {
                locations = config.library_dirs;
                locations.push(config.downloads_dir);
            }
            let mut failed = false;
            for location in locations {
                match app
                    .library
                    .import(Path::new(&location), None, app.operations.clone(), None)
                    .await
                {
                    Ok(result) => {
                        prompts.note(&format!(
                            "{location}: indexed {}; {} skipped/errors.",
                            result.tracks.len(),
                            result.errors.len()
                        ));
                        for error in result.errors {
                            print(&redact(&error))?;
                        }
                    }
                    Err(error) => {
                        print(&format!("{location}: {}", redact(&error.message)))?;
                        failed = true;
                    }
                }
            }
            return Ok(u8::from(failed));
        }
        Some(("import", args)) => {
            let config = app.settings()?;
            let copy_to = enabled(args, "copy").then(|| Path::new(&config.library_dirs[0]));
            let result = app
                .library
                .import(
                    Path::new(&text(args, "location")),
                    copy_to,
                    app.operations.clone(),
                    None,
                )
                .await?;
            prompts.note(&format!(
                "Indexed {} tracks. {} skipped/errors.",
                result.tracks.len(),
                result.errors.len()
            ));
            for error in &result.errors {
                print(&redact(error))?;
            }
            return Ok(u8::from(!result.errors.is_empty()));
        }
        Some(("inspect", args)) => {
            let input = text(args, "id");
            let matches = app
                .store
                .library("")?
                .into_iter()
                .filter(|track| track.id.starts_with(&input))
                .collect::<Vec<_>>();
            let file = if matches.len() == 1 {
                PathBuf::from(&matches[0].path)
            } else {
                expand_path(&input)?
            };
            json(&app.audio.probe(&file, app.operations.clone()).await?)?;
        }
        Some(("convert", args)) => {
            json(
                &app.library
                    .convert(
                        &track_id(app, &text(args, "id"))?,
                        &text(args, "format"),
                        Path::new(&text(args, "output")),
                        app.operations.clone(),
                    )
                    .await?,
            )?;
        }
        Some(("duplicates", _)) => json(&app.store.duplicate_groups()?)?,
        Some(("missing", _)) => json(&app.library.missing().await?)?,
        Some(("edit", args)) => {
            let id = track_id(app, &text(args, "id"))?;
            let track = app
                .store
                .track(&id)?
                .ok_or_else(|| Error::new("NOT_FOUND", "Library track not found."))?;
            let corrections = Corrections {
                title: optional(args, "title"),
                artist: optional(args, "artist"),
                album: optional(args, "album"),
            };
            let mut fields = serde_json::Map::new();
            for (key, value) in [
                ("title", &corrections.title),
                ("artist", &corrections.artist),
                ("album", &corrections.album),
            ] {
                if let Some(value) = value {
                    fields.insert(key.into(), Value::String(value.clone()));
                }
            }
            let write_tags = enabled(args, "write-tags");
            print(&format!(
                "Update {}: {}{}",
                track.title,
                Value::Object(fields),
                if write_tags {
                    format!(
                        "\nWrite tags: {}\nAn original backup will be retained beside the file.",
                        track.path
                    )
                } else {
                    "\nChanges apply to the library index.".into()
                }
            ))?;
            if write_tags
                && !enabled(args, "yes")
                && (!prompts.interactive()
                    || !prompts
                        .confirm("Write these tags to the audio file?", false)
                        .await?)
            {
                return Ok(0);
            }
            json(&app.library.correct(&id, corrections, write_tags).await?)?;
        }
        Some(("organize", args)) => {
            let root = expand_path(text(args, "destination"))?;
            let plan = app.library.plan_organization(
                &app.store.library("")?,
                &root,
                &text(args, "structure"),
            )?;
            json(&plan)?;
            print(&format!("{} files would move.", plan.len()))?;
            if !plan.is_empty() {
                if enabled(args, "apply")
                    || prompts.interactive()
                        && prompts
                            .confirm("Apply this file organization plan?", false)
                            .await?
                {
                    app.library.organize(&plan, &root).await?;
                    print(&format!("Organized {} files.", plan.len()))?;
                } else {
                    print("Preview only. Use --apply to execute this plan.")?;
                }
            }
        }
        Some(("export", args)) => {
            let file = expand_path(text(args, "file"))?;
            app.library.export_manifest(&file).await?;
            print(&format!("Exported {}", file.display()))?;
        }
        _ => {
            let indexed = app.store.library(&list(options, "query").join(" "))?;
            let tracks: Vec<_> = available_tracks(&indexed).collect();
            if enabled(options, "json") {
                json(&tracks)?;
            } else {
                print(&format!("{} available tracks", tracks.len()))?;
                for track in tracks {
                    print(&format!(
                        "{}  {} — {} · {} · {:.0} kb/s\n          {}",
                        track.id.chars().take(8).collect::<String>(),
                        track.title,
                        track.artist,
                        track.codec,
                        track.bitrate,
                        track.path
                    ))?;
                }
            }
        }
    }
    Ok(0)
}

async fn playlists_command(
    app: &Arc<MusicDL>,
    prompts: Arc<CliPrompts>,
    options: &ArgMatches,
) -> Result<u8> {
    match options.subcommand() {
        Some(("create", args)) => json(&app.playlists.create(&text(args, "name"))?)?,
        Some(("show", args)) => json(
            &app.store
                .playlist_tracks(&playlist_id(app, &text(args, "playlist"))?)?,
        )?,
        Some(("rename", args)) => {
            app.playlists.rename(
                &playlist_id(app, &text(args, "playlist"))?,
                &text(args, "name"),
            )?;
            print("Playlist renamed.")?;
        }
        Some(("delete", args)) => {
            let id = playlist_id(app, &text(args, "playlist"))?;
            if enabled(args, "yes")
                || prompts.interactive()
                    && prompts
                        .confirm("Delete this playlist? Audio files are retained.", false)
                        .await?
            {
                app.playlists.delete(&id)?;
                print("Playlist deleted.")?;
            } else {
                print("No change. Use --yes to confirm deletion.")?;
            }
        }
        Some((action @ ("add" | "remove" | "reorder"), args)) => {
            let ids = list(args, "ids")
                .iter()
                .map(|id| {
                    track_id(app, id).map_err(|_| {
                        Error::new(
                            "NOT_FOUND",
                            format!("Track ID is missing or ambiguous: {id}"),
                        )
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let id = playlist_id(app, &text(args, "playlist"))?;
            match action {
                "add" => app.playlists.add(&id, &ids)?,
                "remove" => app.playlists.remove(&id, &ids)?,
                _ => app.playlists.reorder(&id, &ids)?,
            }
            print("Playlist updated.")?;
        }
        Some(("import", args)) => {
            let file = text(args, "file");
            let name = optional(args, "name").unwrap_or_else(|| {
                Path::new(&file)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
            json(
                &app.playlists
                    .import(Path::new(&file), &name, &app.library)
                    .await?,
            )?;
        }
        Some(("export", args)) => {
            let file = expand_path(text(args, "file"))?;
            app.playlists
                .export(
                    &playlist_id(app, &text(args, "playlist"))?,
                    &file,
                    !enabled(args, "absolute"),
                )
                .await?;
            print(&format!("Exported {}", file.display()))?;
        }
        _ => {
            let items = app.store.playlists()?;
            if items.is_empty() {
                print("No playlists. Use musicdl playlists create <name>.")?;
            }
            for playlist in items {
                print(&format!(
                    "{}  {} · {} tracks",
                    playlist.id.chars().take(8).collect::<String>(),
                    playlist.name,
                    app.store.playlist_tracks(&playlist.id)?.len()
                ))?;
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod download_arguments {
    use super::*;

    #[test]
    fn named_commands_keep_their_own_options() {
        let parse = |argv: &[&str]| {
            cli()
                .try_get_matches_from(
                    legacy_parent_options(argv.iter().map(OsString::from).collect()).unwrap(),
                )
                .unwrap()
        };
        let converted = parse(&[
            "musicdl", "library", "convert", "track", "--format", "m4a", "--output", "test.m4a",
        ]);
        let convert = converted
            .subcommand_matches("library")
            .unwrap()
            .subcommand_matches("convert")
            .unwrap();
        assert_eq!(
            convert.get_one::<String>("format").map(String::as_str),
            Some("m4a")
        );

        let queued = parse(&["musicdl", "queue", "retry", "track", "--queue-only"]);
        let retry = queued
            .subcommand_matches("queue")
            .unwrap()
            .subcommand_matches("retry")
            .unwrap();
        assert!(retry.get_flag("queue-only"));

        let exported = parse(&[
            "musicdl",
            "export",
            "folder",
            "--playlist",
            "Favorites",
            "--yes",
        ]);
        let export = exported.subcommand_matches("export").unwrap();
        assert!(export.get_flag("yes"));
        assert_eq!(
            export.get_one::<String>("playlist").map(String::as_str),
            Some("Favorites")
        );
    }

    #[test]
    fn accepts_joined_input_and_separate_trailing_urls_with_options() {
        let first = "https://open.spotify.com/playlist/6OKuYIIa079eYDaROuex0y?si=fixture";
        let second = "https://www.youtube.com/watch?v=AAAAAAAAAAA&list=PL_fixture";
        let joined = format!("{first} {second}");
        for urls in [vec![joined.as_str()], vec![first, second]] {
            let argv = ["musicdl", "download"]
                .into_iter()
                .chain(urls)
                .chain(["--out", "a folder", "--yes", "--queue-only"])
                .map(OsString::from)
                .collect();
            let parsed = cli()
                .try_get_matches_from(legacy_parent_options(argv).unwrap())
                .unwrap();
            let options = parsed.subcommand_matches("download").unwrap();
            assert_eq!(download_urls(options), joined);
            let flags = download_flags(options);
            assert!(flags.yes && enabled(options, "queue-only"));
            assert_eq!(flags.out.as_deref(), Some(Path::new("a folder")));
        }
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;
    use musicdl_core::{
        settings::{AppPaths, defaults},
        store::Store,
    };
    use musicdl_media::process::ProcessRunner;

    fn fixture_app(root: &Path) -> Result<Arc<MusicDL>> {
        let paths = AppPaths {
            config: root.into(),
            state: root.into(),
            settings: root.join("config.json"),
            database: root.join("musicdl.sqlite"),
            staging: root.join("staging"),
            lock: root.join("worker.lock"),
        };
        let store = Store::open(&paths.database)?;
        Ok(MusicDL::new(
            defaults(root),
            paths,
            store,
            Arc::new(ProcessRunner),
        ))
    }

    #[tokio::test]
    async fn config_sets_discord_options_from_a_fresh_profile() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let app = fixture_app(directory.path())?;
        let prompts = Arc::new(CliPrompts::new());
        for (key, value) in [
            ("discordPresence", "false"),
            ("discordApplicationId", "123456789012345678"),
        ] {
            let args = cli()
                .try_get_matches_from(["musicdl", "config", "set", key, value])
                .unwrap();
            assert_eq!(dispatch(&app, prompts.clone(), &args).await?, 0);
        }
        assert!(!app.settings()?.discord_presence);
        assert_eq!(
            app.settings()?.discord_application_id.as_deref(),
            Some("123456789012345678")
        );
        let clear = cli()
            .try_get_matches_from(["musicdl", "config", "set", "discordApplicationId", ""])
            .unwrap();
        assert_eq!(dispatch(&app, prompts, &clear).await?, 0);
        assert!(app.settings()?.discord_application_id.is_none());
        app.close().await
    }

    #[tokio::test]
    async fn config_sets_transitions_from_a_fresh_profile() -> Result<()> {
        use musicdl_core::settings::{TrackTransition, load_settings};
        let directory = tempfile::tempdir()?;
        let app = fixture_app(directory.path())?;
        let prompts = Arc::new(CliPrompts::new());
        for (key, value) in [("trackTransition", "smart"), ("crossfadeSeconds", "8")] {
            let args = cli()
                .try_get_matches_from(["musicdl", "config", "set", key, value])
                .unwrap();
            assert_eq!(dispatch(&app, prompts.clone(), &args).await?, 0);
        }
        let saved = load_settings(&app.paths)?;
        assert_eq!(saved.track_transition, TrackTransition::Smart);
        assert_eq!(saved.crossfade_seconds, 8);
        app.close().await
    }

    #[tokio::test]
    async fn config_sets_and_clears_tuning_from_a_fresh_profile() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let app = fixture_app(directory.path())?;
        let prompts = Arc::new(CliPrompts::new());
        let set = |value| {
            cli()
                .try_get_matches_from(["musicdl", "config", "set", "tuning", value])
                .unwrap()
        };
        let curve = r#"{"bitrateKbps":192,"gains":[1,2,0,-1,0,3]}"#;
        assert_eq!(dispatch(&app, prompts.clone(), &set(curve)).await?, 0);
        let saved = musicdl_core::settings::load_settings(&app.paths)?;
        let tuning = saved.tuning.expect("EQ should be saved");
        assert_eq!(tuning.bitrate_kbps, Some(192));
        assert_eq!(tuning.gains.gains(), &[1, 2, 0, -1, 0, 3]);

        assert_eq!(dispatch(&app, prompts, &set("null")).await?, 0);
        assert!(
            musicdl_core::settings::load_settings(&app.paths)?
                .tuning
                .is_none()
        );
        app.close().await
    }

    #[tokio::test]
    async fn queue_returns_failure_for_a_newly_failed_playlist_export() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let app = fixture_app(root)?;
        let output = root.join("fixture.m3u8");
        let batch = app.store.create_download_playlist(
            "Fixture",
            &[],
            &output.to_string_lossy(),
            "mp3",
            None,
        )?;
        // A user can delete the local playlist before its pending export finishes.
        app.store.delete_playlist(&batch.playlist_id)?;

        let first = run_queue(&app).await?;
        assert_eq!(app.store.download_playlists()?[0].status, "failed");
        assert_eq!(first, 1);
        assert_eq!(
            run_queue(&app).await?,
            0,
            "a historical failure must not fail an idle run"
        );
        app.close().await?;
        Ok(())
    }
}
