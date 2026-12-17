use crate::{
    enrollment::{EnrollmentOptions, group_selections},
    manager::DownloadManager,
    source::SourcePipeline,
};
use musicdl_core::{
    error::{Error, Result},
    prompts::{Choice, MetadataProgress, PromptPort},
    safety::{expand_path, js_space},
    settings::{AppPaths, Settings, app_paths, load_settings, save_settings, validate_settings},
    store::Store,
    types::{AudioTuning, JobDownloadOptions, ResolvedInput, Selection, SelectionFlags},
};
use musicdl_library::{check_cancel, library::Library, playlists::PlaylistManager};
use musicdl_media::{
    audio::AudioProcessor,
    process::{ProcessRunner, Runner},
    resolver::{Resolver, select_tracks},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Input cancellation also owns pending prompts. Provider work keeps its own cleanup path.
struct OperationPrompts {
    inner: Arc<dyn PromptPort>,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl PromptPort for OperationPrompts {
    fn interactive(&self) -> bool {
        self.inner.interactive()
    }
    async fn select(
        &self,
        message: &str,
        options: &[Choice],
        initial: Option<&str>,
    ) -> Result<String> {
        tokio::select! { biased; _ = self.cancel.cancelled() => Err(Error::cancelled()), result = self.inner.select(message, options, initial) => result }
    }
    async fn multiselect(
        &self,
        message: &str,
        options: &[Choice],
        initial: &[String],
    ) -> Result<Vec<String>> {
        tokio::select! { biased; _ = self.cancel.cancelled() => Err(Error::cancelled()), result = self.inner.multiselect(message, options, initial) => result }
    }
    async fn confirm(&self, message: &str, initial: bool) -> Result<bool> {
        tokio::select! { biased; _ = self.cancel.cancelled() => Err(Error::cancelled()), result = self.inner.confirm(message, initial) => result }
    }
    async fn text(&self, message: &str, initial: &str) -> Result<String> {
        tokio::select! { biased; _ = self.cancel.cancelled() => Err(Error::cancelled()), result = self.inner.text(message, initial) => result }
    }
    fn note(&self, message: &str) {
        self.inner.note(message);
    }
    fn metadata(&self, progress: Option<MetadataProgress>) {
        self.inner.metadata(progress);
    }
}

pub use crate::enrollment::LocalPlaylistRequest;

#[derive(Clone, Debug, Default)]
pub struct DownloadFlags {
    pub single: bool,
    pub playlist: bool,
    pub yes: bool,
    pub format: Option<String>,
    pub out: Option<PathBuf>,
    pub local_playlist: Option<LocalPlaylistRequest>,
    pub edit_metadata: bool,
    pub spotify_track_list: Option<PathBuf>,
}

impl DownloadFlags {
    fn selection(&self) -> SelectionFlags {
        SelectionFlags {
            single: self.single,
            playlist: self.playlist,
            yes: self.yes,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DownloadSummary {
    pub added: usize,
    pub skipped: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Urls(Vec<String>),
    Query(String),
}

pub fn split_input(input: &str) -> Result<Input> {
    let input = input.trim_matches(js_space);
    if input.is_empty() || input.encode_utf16().count() > 65_536 {
        return Err(Error::new(
            "INVALID_INPUT",
            "Enter URLs or a song title and artist.",
        ));
    }
    let parts = input
        .split(js_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let url = |value: &str| {
        value
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
            || value
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    };
    if parts.iter().any(|part| url(part)) {
        if !parts.iter().all(|part| url(part)) {
            return Err(Error::new(
                "INVALID_INPUT",
                "Paste only URLs together, or enter one search query.",
            ));
        }
        if parts.len() > 100 {
            return Err(Error::new("INPUT_LIMIT", "Paste up to 100 URLs at a time."));
        }
        let mut seen = HashSet::new();
        return Ok(Input::Urls(
            parts
                .into_iter()
                .filter(|part| seen.insert(*part))
                .map(str::to_owned)
                .collect(),
        ));
    }
    if input.split_once(':').is_some_and(|(scheme, _)| {
        scheme
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && scheme
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'+' | b'.' | b'-'))
    }) {
        return Err(Error::new(
            "INVALID_URL",
            "Only HTTP(S) URLs are supported.",
        ));
    }
    Ok(Input::Query(input.to_owned()))
}

pub async fn confirm_batch(
    count: usize,
    threshold: usize,
    yes: bool,
    prompts: &dyn PromptPort,
) -> Result<bool> {
    if count < threshold || yes {
        return Ok(true);
    }
    if !prompts.interactive() {
        return Err(Error::new(
            "CONFIRMATION",
            format!(
                "{count} tracks selected. Large batches require --yes or interactive confirmation."
            ),
        ));
    }
    prompts
        .confirm(&format!("Download {count} selected tracks?"), false)
        .await
}

pub struct MusicDL {
    pub config: Arc<RwLock<Settings>>,
    pub paths: AppPaths,
    pub store: Store,
    pub runner: Arc<dyn Runner>,
    pub resolver: Resolver,
    pub audio: Arc<AudioProcessor>,
    pub manager: Arc<DownloadManager>,
    pub library: Library,
    pub playlists: PlaylistManager,
    pub operations: CancellationToken,
    input: Mutex<Option<CancellationToken>>,
    input_busy: watch::Sender<bool>,
    closed: AtomicBool,
}

struct InputGuard<'a> {
    app: &'a MusicDL,
    prompts: Arc<dyn PromptPort>,
}
impl Drop for InputGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut input) = self.app.input.lock() {
            *input = None;
        }
        self.app.input_busy.send_replace(false);
        self.prompts.metadata(None);
    }
}

impl MusicDL {
    pub fn open() -> Result<Arc<Self>> {
        let paths = app_paths()?;
        let config = load_settings(&paths)?;
        let store = Store::open(&paths.database)?;
        Ok(Self::new(config, paths, store, Arc::new(ProcessRunner)))
    }

    pub fn new(
        config: Settings,
        paths: AppPaths,
        store: Store,
        runner: Arc<dyn Runner>,
    ) -> Arc<Self> {
        let resolver = Resolver::new(
            runner.clone(),
            config.tools.clone(),
            config.allow_local_urls,
        );
        Self::new_with_resolver(config, paths, store, runner, resolver)
    }

    /// Dependency-injection boundary for deterministic provider tests. The production
    /// constructor above always selects the native provider adapters.
    pub fn new_with_resolver(
        config: Settings,
        paths: AppPaths,
        store: Store,
        runner: Arc<dyn Runner>,
        resolver: Resolver,
    ) -> Arc<Self> {
        let audio = Arc::new(AudioProcessor::new(
            runner.clone(),
            config.tools.clone(),
            config.allow_local_urls,
        ));
        let config = Arc::new(RwLock::new(config));
        let pipeline = Arc::new(SourcePipeline::new(
            runner.clone(),
            config.clone(),
            audio.clone(),
        ));
        let manager =
            DownloadManager::new(store.clone(), config.clone(), pipeline, paths.state.clone());
        let library = Library::new(store.clone(), audio.clone());
        let playlists = PlaylistManager::new(store.clone());
        let (input_busy, _) = watch::channel(false);
        Arc::new(Self {
            config,
            paths,
            store,
            runner,
            resolver,
            audio,
            manager,
            library,
            playlists,
            operations: CancellationToken::new(),
            input: Mutex::new(None),
            input_busy,
            closed: AtomicBool::new(false),
        })
    }

    pub fn settings(&self) -> Result<Settings> {
        self.config
            .read()
            .map(|config| config.clone())
            .map_err(|_| Error::new("CONFIG", "Settings lock failed."))
    }

    pub fn update_config(&self, patch: Value) -> Result<()> {
        let mut current = serde_json::to_value(self.settings()?)?;
        let object = current
            .as_object_mut()
            .ok_or_else(|| Error::new("CONFIG", "Invalid settings object."))?;
        let patch = patch
            .as_object()
            .ok_or_else(|| Error::new("CONFIG", "Settings changes must be an object."))?;
        for (key, value) in patch {
            object.insert(key.clone(), value.clone());
        }
        let valid = validate_settings(current)?;
        let saved = save_settings(&valid, &self.paths)?;
        *self
            .config
            .write()
            .map_err(|_| Error::new("CONFIG", "Settings lock failed."))? = saved;
        Ok(())
    }

    pub fn cancel_input(&self) {
        if let Ok(input) = self.input.lock()
            && let Some(operation) = input.as_ref()
        {
            operation.cancel();
        }
    }

    pub fn input_is_busy(&self) -> bool {
        *self.input_busy.borrow()
    }

    pub async fn close(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.operations.cancel();
        let mut busy = self.input_busy.subscribe();
        while *busy.borrow_and_update() {
            if busy.changed().await.is_err() {
                break;
            }
        }
        self.manager.stop().await?;
        self.store.close()
    }

    pub async fn download_input(
        &self,
        input: &str,
        flags: DownloadFlags,
        prompts: Arc<dyn PromptPort>,
    ) -> Result<DownloadSummary> {
        check_cancel(&self.operations)?;
        let operation = self.operations.child_token();
        {
            let mut active = self
                .input
                .lock()
                .map_err(|_| Error::new("BUSY", "Input operation lock failed."))?;
            if active.is_some() {
                return Err(Error::new("BUSY", "Another input is still being resolved."));
            }
            *active = Some(operation.clone());
            self.input_busy.send_replace(true);
        }
        let _guard = InputGuard {
            app: self,
            prompts: prompts.clone(),
        };
        let prompts: Arc<dyn PromptPort> = Arc::new(OperationPrompts {
            inner: prompts,
            cancel: operation.clone(),
        });
        self.resolve_selection(input, flags, prompts, operation)
            .await
    }

    async fn resolve_selection(
        &self,
        input: &str,
        flags: DownloadFlags,
        prompts: Arc<dyn PromptPort>,
        cancel: CancellationToken,
    ) -> Result<DownloadSummary> {
        if flags.single && flags.playlist {
            return Err(Error::new(
                "SELECTION",
                "--single and --playlist cannot be used together.",
            ));
        }
        let input = split_input(input)?;
        if flags.spotify_track_list.is_some()
            && !matches!(&input, Input::Urls(urls) if urls.len() == 1)
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "Use --spotify-track-list with one Spotify playlist URL.",
            ));
        }
        let mut selections = Vec::new();
        match input {
            Input::Urls(urls) => {
                for url in urls {
                    check_cancel(&cancel)?;
                    prompts.note("Reading provider metadata…");
                    let reporter = prompts.clone();
                    let resolved = self
                        .resolver
                        .resolve_with_track_list(
                            &url,
                            flags.spotify_track_list.as_deref(),
                            cancel.clone(),
                            Some(Arc::new(move |progress| reporter.metadata(progress))),
                        )
                        .await?;
                    if let ResolvedInput::Track { track } | ResolvedInput::Context { track, .. } =
                        &resolved
                    {
                        let artist = track
                            .artist
                            .as_ref()
                            .map(|value| format!(" — {value}"))
                            .unwrap_or_default();
                        let album = track
                            .album
                            .as_ref()
                            .map(|value| format!("\nAlbum: {value}"))
                            .unwrap_or_default();
                        let source = track
                            .source
                            .as_ref()
                            .and_then(|source| {
                                source.codec.as_ref().map(|codec| {
                                    format!(
                                        "\nSource: {codec}{}",
                                        source
                                            .bitrate
                                            .map(|value| format!(" · {value} kb/s"))
                                            .unwrap_or_default()
                                    )
                                })
                            })
                            .unwrap_or_default();
                        prompts.note(&format!("{}{artist}{album}{source}", track.title));
                    }
                    if url.contains("open.spotify.com") {
                        prompts.note("MusicDL uses Spotify metadata to find matching audio on YouTube. Matches may differ from the release.");
                    }
                    selections.push(
                        select_tracks(
                            &self.resolver,
                            resolved,
                            flags.selection(),
                            prompts.as_ref(),
                            cancel.clone(),
                        )
                        .await?,
                    );
                }
            }
            Input::Query(query) => {
                if !prompts.interactive() {
                    return Err(Error::new(
                        "INTERACTIVE_REQUIRED",
                        "Search selection requires a terminal. Use musicdl search to list results.",
                    ));
                }
                let results = self.resolver.search(&query, cancel.clone()).await?;
                let options = results
                    .iter()
                    .map(|track| musicdl_core::prompts::Choice {
                        value: track.key.clone(),
                        label: format!(
                            "{}{}{}",
                            track.title,
                            track
                                .artist
                                .as_ref()
                                .map(|artist| format!(" — {artist}"))
                                .unwrap_or_default(),
                            track
                                .duration
                                .filter(|value| *value != 0.0)
                                .map(|value| format!(" ({:.0}s)", (value + 0.5).floor()))
                                .unwrap_or_default()
                        ),
                        hint: None,
                    })
                    .collect::<Vec<_>>();
                let chosen: HashSet<_> = prompts
                    .multiselect("Search results · select tracks to download", &options, &[])
                    .await?
                    .into_iter()
                    .collect();
                selections.push(Selection {
                    tracks: results
                        .into_iter()
                        .filter(|track| chosen.contains(&track.key))
                        .collect(),
                    collection: None,
                });
            }
        }
        let config = self.settings()?;
        let mut groups = group_selections(selections, config.playlist_folders)?;
        let has_collection = groups.iter().any(|group| group.collection.is_some());
        let count = groups
            .iter()
            .map(|selection| selection.tracks.len())
            .sum::<usize>();
        if count == 0 {
            prompts.note("No tracks selected.");
            return Ok(DownloadSummary::default());
        }
        let format = flags.format.unwrap_or_else(|| config.format.clone());
        let tuning = config
            .tuning
            .clone()
            .unwrap_or_else(|| AudioTuning::defaults(&config.format))
            .for_format(&format);
        let output_root = flags
            .out
            .as_deref()
            .map(expand_path)
            .transpose()?
            .map(|path| path.to_string_lossy().into_owned());
        prompts.note(&format!(
            "{count} track{} selected · {}",
            if count == 1 { "" } else { "s" },
            format.to_uppercase()
        ));
        if !confirm_batch(
            count,
            config.large_batch_threshold as usize,
            flags.yes,
            prompts.as_ref(),
        )
        .await?
        {
            return Ok(DownloadSummary::default());
        }
        if flags.edit_metadata {
            for track in groups.iter_mut().flat_map(|group| &mut group.tracks) {
                track.title = prompts.text("Song title", &track.title).await?;
                track.artist = Some(
                    prompts
                        .text("Artist", track.artist.as_deref().unwrap_or(""))
                        .await?,
                );
                track.album = Some(
                    prompts
                        .text("Album", track.album.as_deref().unwrap_or(""))
                        .await?,
                );
                track.confidence = "manual".into();
                if track.title.trim_matches(js_space).is_empty() {
                    return Err(Error::new("METADATA", "Song title cannot be empty."));
                }
            }
        }
        let mut playlist = flags.local_playlist;
        if playlist.is_none() && config.create_playlist && has_collection {
            playlist = Some(LocalPlaylistRequest::Auto);
        }
        if playlist.is_none()
            && has_collection
            && prompts.interactive()
            && prompts
                .confirm("Create a local M3U8 playlist after downloading?", false)
                .await?
        {
            playlist = Some(LocalPlaylistRequest::Auto);
        }
        let results = self
            .manager
            .enroll(
                groups,
                config,
                EnrollmentOptions {
                    format,
                    playlist,
                    batch_id: None,
                    download: Some(JobDownloadOptions {
                        tuning: Some(tuning),
                        output_root,
                        output_reservation: None,
                    }),
                },
                cancel,
            )
            .await?;
        let mut output = DownloadSummary::default();
        let mut folders = Vec::new();
        for queued in results {
            output.added += queued.added.len();
            output.skipped += queued.skipped.len();
            if let Some(destination) = &queued.destination {
                folders.push(
                    Path::new(&destination.directory)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        self.manager.sync_playlists().await?;
        let mut seen = HashSet::new();
        folders.retain(|folder| seen.insert(folder.clone()));
        prompts.note(&format!(
            "Queued {} track{}{}.{}",
            output.added,
            if output.added == 1 { "" } else { "s" },
            if output.skipped == 0 {
                String::new()
            } else {
                format!(" · {} duplicates skipped", output.skipped)
            },
            if folders.is_empty() {
                String::new()
            } else {
                format!("\nCollection folders: {}", folders.join(", "))
            }
        ));
        Ok(output)
    }
}
