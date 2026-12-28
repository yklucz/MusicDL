use crate::{
    Options, Summary,
    common::{self, Context, fail, suffix, text},
    launcher,
};
use musicdl_bundle::{self as bundle, WindowsArch};
use musicdl_core::{error::Result, safety::hash_file};
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
};

const UV: &str = "0.13.8";
const DENO: &str = "2.9.8";
const PYTHON: &str = "3.13";
const YTDLP: &str = "2026.12.06";

pub(crate) fn toolset() -> String {
    format!("tools-{UV}-{DENO}-{PYTHON}-{YTDLP}")
}

pub fn run(options: Options, release: Option<semver::Version>) -> Result<Summary> {
    let mut context = Context::new(options, release)?;
    if context.release.is_none() && !context.options.root.join("rust/app/Cargo.toml").is_file() {
        return Err(fail("Supply the root of a MusicDL checkout."));
    }
    println!("MusicDL setup for {}/{}", context.platform, context.arch);
    let _installation_lock = if context.release.is_some() && !context.readonly() {
        let base = context.options.root.join(".tools");
        require_owned_directory(&base)?;
        Some(installation_lock(&base, false)?)
    } else {
        None
    };
    if !context.readonly() {
        launcher::preflight(&context)?;
        require_owned_directory(&context.tools())?;
    }
    ensure_ffmpeg(&mut context)?;
    let deno = ensure_deno(&context)?;
    let media_bin = ensure_environment(&context)?;
    let executable = std::env::current_exe()?;
    run_doctor(&context, &executable, &deno, &media_bin, false)?;
    if context.readonly() {
        println!("MusicDL dependency check passed.");
        return Ok(Summary {
            checked: true,
            installed: false,
            command: None,
            bin_dir: context.bin,
        });
    }
    let command = launcher::install(&context, &executable, &media_bin)?;
    let summary = report_success(&context, command);
    if context.release.is_some() {
        println!(
            "Optional Discord presence: add your public Application ID in F4 Settings. \
             See https://github.com/yklucz/MusicDL#discord-presence."
        );
    }
    Ok(summary)
}

fn report_success(context: &Context, command: PathBuf) -> Summary {
    println!("MusicDL installed successfully at {}", command.display());
    println!("Doctor passed. Open a new terminal and run musicdl.");
    Summary {
        checked: true,
        installed: true,
        command: Some(command),
        bin_dir: context.bin.clone(),
    }
}

pub(crate) fn bundled_binary(root: &Path, version: &semver::Version) -> PathBuf {
    root.join(".tools/musicdl/bundles")
        .join(version.to_string())
        .join(bundle::APP)
}

pub(crate) fn run_bundle(options: Options, version: semver::Version) -> Result<Summary> {
    let context = Context::new(options, Some(version.clone()))?;
    if context.platform != "windows" {
        return Err(fail("This offline bundle requires Windows."));
    }
    let arch = match context.arch.as_str() {
        "x86_64" => WindowsArch::X64,
        "aarch64" => WindowsArch::Arm64,
        _ => return Err(fail("This offline bundle requires Windows x64 or ARM64.")),
    };
    let source = std::env::current_exe()?;
    let source = source
        .parent()
        .ok_or_else(|| fail("Missing Windows bundle directory."))?;
    let base = context.options.root.join(".tools");
    require_owned_directory(&base)?;
    let _lock = installation_lock(&base, false)?;
    launcher::prepare(&context)?;
    let bundles = context.managed().join("bundles");
    require_owned_directory(&bundles)?;
    let executable = bundled_binary(&context.options.root, &version);
    let destination = bundles.join(version.to_string());
    let stage = tempfile::tempdir_in(&bundles)?;
    copy_bundle(source, stage.path(), arch)?;
    check_bundle(&context, stage.path())?;
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.is_dir() && same_bundle(stage.path(), &destination, arch)? => {}
        Ok(_) => {
            return Err(fail(
                "A different bundle for this MusicDL version is already installed.",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::rename(stage.path(), &destination)?;
        }
        Err(error) => return Err(error.into()),
    }
    let command = launcher::activate(&context, &executable, &destination.join("tools"))?;
    Ok(report_success(&context, command))
}

fn copy_bundle(source: &Path, destination: &Path, arch: WindowsArch) -> Result<()> {
    let names = bundle::files(source, arch)?;
    fs::create_dir(destination.join("tools"))?;
    for name in names {
        let target = destination.join(&name);
        fs::create_dir_all(target.parent().expect("bundle file has a parent"))?;
        fs::copy(source.join(name), target)?;
    }
    Ok(())
}

fn same_bundle(left: &Path, right: &Path, arch: WindowsArch) -> Result<bool> {
    let names = bundle::files(left, arch)?;
    if names != bundle::files(right, arch)? {
        return Ok(false);
    }
    for name in names {
        if hash_file(left.join(&name))? != hash_file(right.join(&name))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn check_bundle(context: &Context, directory: &Path) -> Result<()> {
    let bin = directory.join("tools");
    run_doctor(
        context,
        &directory.join(bundle::APP),
        &bin.join("deno.exe"),
        &bin,
        true,
    )
}

pub(crate) fn installation_lock(tools: &Path, shared: bool) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(tools.join("install.lock"))?;
    let lock = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    lock.map_err(|error| {
        fail(format!(
            "Close other MusicDL sessions and retry. Installation lock: {error}"
        ))
    })?;
    if tools.join("uninstall.pending").try_exists()? {
        return Err(fail(
            "MusicDL uninstall is still running. Wait for it to finish.",
        ));
    }
    Ok(file)
}

fn require_owned_directory(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(fail(format!(
            "Expected a real tools directory at {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn ensure_ffmpeg(context: &mut Context) -> Result<()> {
    let missing = || {
        ["ffmpeg", "ffprobe"]
            .into_iter()
            .filter(|tool| !context.available(*tool, &["-version"]))
            .collect::<Vec<_>>()
    };
    let absent = missing();
    if absent.is_empty() {
        return Ok(());
    }
    if context.readonly() || context.options.no_system {
        return Err(fail(format!(
            "Missing prerequisites: {}. Install FFmpeg and ffprobe or use a normal interactive install.",
            absent.join(", ")
        )));
    }
    let packages = match context.platform {
        "macos" => {
            if !context.available("brew", &["--version"]) {
                let url = "https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh";
                if !common::consent(&format!(
                    "Download the official Homebrew installer from {url} and run it with /bin/bash. It may request administrator access and the Command Line Tools."
                ))? {
                    return Err(fail(
                        "Homebrew installation declined. Provide FFmpeg and ffprobe on PATH.",
                    ));
                }
                let staging = tempfile::tempdir_in(context.tools())?;
                let script = staging.path().join("brew-install.sh");
                fs::write(&script, common::download(url)?)?;
                context.require("/bin/bash", &[text(&script)?.into()])?;
                if !context.available("brew", &["--version"]) {
                    return Err(fail(
                        "Homebrew is unavailable after installation. Open a new terminal or add it to PATH.",
                    ));
                }
            }
            vec![("brew", vec!["install", "ffmpeg"])]
        }
        "windows" if context.available("winget", &["--version"]) => {
            let (package, architecture) = if context.arch == "aarch64" {
                ("BtbN.FFmpeg.GPL.8.1", "arm64")
            } else {
                ("Gyan.FFmpeg", "x64")
            };
            vec![(
                "winget",
                vec![
                    "install",
                    "--id",
                    package,
                    "--architecture",
                    architecture,
                    "--exact",
                    "--source",
                    "winget",
                    "--accept-source-agreements",
                    "--accept-package-agreements",
                ],
            )]
        }
        "windows" => {
            return Err(fail(
                "Install winget/App Installer or provide FFmpeg and ffprobe on PATH.",
            ));
        }
        _ => {
            if context.available("apt-get", &["--version"]) {
                vec![
                    ("sudo", vec!["apt-get", "update"]),
                    ("sudo", vec!["apt-get", "install", "ffmpeg"]),
                ]
            } else if context.available("dnf", &["--version"]) {
                vec![("sudo", vec!["dnf", "install", "ffmpeg"])]
            } else if context.available("zypper", &["--version"]) {
                vec![("sudo", vec!["zypper", "install", "ffmpeg"])]
            } else if context.available("pacman", &["--version"]) {
                vec![("sudo", vec!["pacman", "-S", "ffmpeg"])]
            } else {
                return Err(fail(
                    "No supported package manager found. Provide native FFmpeg and ffprobe on PATH.",
                ));
            }
        }
    };
    let description = packages
        .iter()
        .map(|(command, args)| format!("  {command} {}", args.join(" ")))
        .collect::<Vec<_>>()
        .join("\n");
    if !common::consent(&format!(
        "Install FFmpeg and ffprobe using the following commands. A system installer may request administrator access.\n{description}"
    ))? {
        return Err(fail(
            "System package installation declined. Provide FFmpeg and ffprobe on PATH.",
        ));
    }
    for (program, args) in packages {
        context.require(
            program,
            &args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
        )?;
    }
    if context.platform == "windows" {
        let script = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; [Environment]::GetEnvironmentVariable('Path','Machine') + ';' + [Environment]::GetEnvironmentVariable('Path','User')";
        let path = context.powershell(script)?;
        let mut paths = std::env::split_paths(&context.path).collect::<Vec<_>>();
        paths.extend(std::env::split_paths(&OsString::from(path.trim())));
        context.path = std::env::join_paths(paths).map_err(|error| fail(error.to_string()))?;
    }
    if !["ffmpeg", "ffprobe"]
        .into_iter()
        .all(|tool| context.available(tool, &["-version"]))
    {
        return Err(fail(
            "FFmpeg or ffprobe is still unavailable. Open a new terminal, verify both on PATH and retry.",
        ));
    }
    Ok(())
}

fn version_matches(output: &str, version: &str) -> bool {
    output.split_whitespace().any(|part| part == version)
}

fn deno_supported(output: &str) -> bool {
    let mut version = output.split_whitespace();
    if version.next() != Some("deno") {
        return false;
    }
    let Some(version) = version.next() else {
        return false;
    };
    let parts = version
        .split('.')
        .map(str::parse::<u32>)
        .collect::<std::result::Result<Vec<_>, _>>();
    parts.is_ok_and(|parts| parts.as_slice() >= [2, 9, 8].as_slice())
}

fn ensure_deno(context: &Context) -> Result<PathBuf> {
    let bin = suffix("deno");
    let target = context.tools().join("deno");
    let managed = target.join(&bin);
    if context
        .capture(&managed, &["--version"])
        .is_ok_and(|version| deno_supported(&version))
    {
        return Ok(managed);
    }
    for directory in std::env::split_paths(&context.path) {
        let executable = directory.join(&bin);
        if executable.is_absolute()
            && context
                .capture(&executable, &["--version"])
                .is_ok_and(|version| deno_supported(&version))
        {
            return Ok(executable);
        }
    }
    if context.readonly() {
        return Err(fail(
            "Deno 2.9.8 or newer is required by yt-dlp. Run the installer to provision it.",
        ));
    }
    if fs::symlink_metadata(&target).is_ok() {
        return Err(fail(format!(
            "An incompatible Deno directory already exists at {}. Inspect it before retrying.",
            target.display()
        )));
    }
    let archive = format!("deno-{}.zip", context.target());
    let url = format!("https://github.com/denoland/deno/releases/download/v{DENO}/{archive}");
    let bytes = common::verified(&url, &archive, ".sha256sum")?;
    let stage = tempfile::tempdir_in(context.tools())?;
    common::zip_binary(bytes, &bin, &stage.path().join(&bin))?;
    let checked = context.capture(stage.path().join(&bin), &["--version"])?;
    if !version_matches(&checked, DENO) {
        return Err(fail("Downloaded Deno did not report the pinned version."));
    }
    fs::rename(stage.path(), &target)?;
    Ok(managed)
}

fn ensure_uv(context: &Context) -> Result<PathBuf> {
    let bin = suffix("uv");
    let target = context.tools().join(format!("uv-{UV}"));
    let managed = target.join(&bin);
    if context.available(&managed, &["--version"]) {
        return Ok(managed);
    }
    // A shell under Windows emulation can expose an x64 uv. Prefer the checked native asset.
    if !(context.platform == "windows" && context.arch == "aarch64")
        && context.available(&bin, &["--version"])
    {
        return Ok(PathBuf::from(bin));
    }
    if context.readonly() {
        return Err(fail(
            "uv is missing. Run the installer to provision the isolated Python environment.",
        ));
    }
    if fs::symlink_metadata(&target).is_ok() {
        return Err(fail(format!(
            "An incompatible uv directory already exists at {}",
            target.display()
        )));
    }
    let package = format!("uv-{}", context.target());
    let archive = format!(
        "{package}.{}",
        if context.platform == "windows" {
            "zip"
        } else {
            "tar.gz"
        }
    );
    let url = format!("https://github.com/astral-sh/uv/releases/download/{UV}/{archive}");
    let bytes = common::verified(&url, &archive, ".sha256")?;
    let stage = tempfile::tempdir_in(context.tools())?;
    let output = stage.path().join(&bin);
    if context.platform == "windows" {
        common::zip_binary(bytes, &bin, &output)?;
    } else {
        let decoder = flate2::read::GzDecoder::new(bytes.as_slice());
        let mut archive = tar::Archive::new(decoder);
        let expected = PathBuf::from(package).join(&bin);
        let mut found = false;
        for entry in archive.entries()? {
            let mut entry = entry?;
            if entry.path()?.as_ref() != expected.as_path() {
                continue;
            }
            if found || !entry.header().entry_type().is_file() || entry.size() > 128 * 1024 * 1024 {
                return Err(fail("Unexpected uv archive member."));
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)?;
            io::copy(&mut entry, &mut file)?;
            found = true;
        }
        if !found {
            return Err(fail("uv executable was missing from the verified archive."));
        }
        common::executable(&output)?;
    }
    if !context
        .capture(&output, &["--version"])
        .is_ok_and(|version| version_matches(&version, UV))
    {
        return Err(fail("Downloaded uv did not report the pinned version."));
    }
    fs::rename(stage.path(), &target)?;
    Ok(managed)
}

fn environment_ready(context: &Context, tools: &Path) -> Result<bool> {
    let python = tools.join(suffix("python"));
    let isolated = tempfile::tempdir()?;
    let probe = |command: &Path, args: &[&str]| {
        let args = args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>();
        context
            .command(command, &args)
            .env("HOME", isolated.path())
            .env("USERPROFILE", isolated.path())
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| {
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            })
    };
    let python_ok = probe(&python, &["--version"])
        .is_some_and(|version| version.starts_with(&format!("Python {PYTHON}.")));
    let ejs_available =
        python_ok && probe(&python, &["-I", "-B", "-c", "import yt_dlp_ejs"]).is_some();
    Ok(ejs_available
        && probe(&tools.join(suffix("yt-dlp")), &["--version"])
            .is_some_and(|output| version_matches(&output, YTDLP)))
}

fn ensure_environment(context: &Context) -> Result<PathBuf> {
    let media_bin = context.python_bin();
    if environment_ready(context, &media_bin)? {
        return Ok(media_bin);
    }
    let legacy_bin = context.tools().join(if context.platform == "windows" {
        "spotdl/Scripts"
    } else {
        "spotdl/bin"
    });
    if !media_bin.exists() && environment_ready(context, &legacy_bin)? {
        return Ok(legacy_bin);
    }
    if context.readonly() {
        return Err(fail(format!(
            "Isolated Python {PYTHON} or yt-dlp {YTDLP} with EJS is missing. Rerun the installer."
        )));
    }
    let uv = ensure_uv(context)?;
    let venv = context.tools().join("ytdlp");
    if fs::symlink_metadata(&venv).is_ok() {
        require_owned_directory(&venv)?;
    }
    context.require(
        &uv,
        &[
            "venv".into(),
            "--python".into(),
            PYTHON.into(),
            "--managed-python".into(),
            "--allow-existing".into(),
            text(&venv)?.into(),
        ],
    )?;
    let python = context.python_bin().join(suffix("python"));
    context.require(
        &uv,
        &[
            "pip".into(),
            "install".into(),
            "--python".into(),
            text(&python)?.into(),
            format!("yt-dlp[default]=={YTDLP}"),
        ],
    )?;
    if !environment_ready(context, &media_bin)? {
        return Err(fail(
            "The isolated tools failed version or EJS checks. Verify the yt-dlp environment and rerun.",
        ));
    }
    Ok(media_bin)
}

fn run_doctor(
    context: &Context,
    executable: &Path,
    deno: &Path,
    media_bin: &Path,
    bundled: bool,
) -> Result<()> {
    let isolated = tempfile::tempdir()?;
    let mut config = musicdl_core::settings::defaults(isolated.path());
    config.tools.ytdlp = text(&media_bin.join(suffix("yt-dlp")))?.into();
    if bundled {
        config.tools.ffmpeg = text(&media_bin.join(suffix("ffmpeg")))?.into();
        config.tools.ffprobe = text(&media_bin.join(suffix("ffprobe")))?.into();
    }
    fs::write(
        isolated.path().join("config.json"),
        serde_json::to_vec(&config)?,
    )?;
    let status = context
        .command(executable, &["doctor".into()])
        .env("MUSICDL_HOME", isolated.path())
        .env("HOME", isolated.path())
        .env("USERPROFILE", isolated.path())
        .env("MUSICDL_DENO", deno)
        .env("DENO_DIR", isolated.path().join("deno"))
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(fail(
            "MusicDL doctor failed in the temporary profile; correct the listed tools and rerun.",
        ));
    }
    Ok(())
}
