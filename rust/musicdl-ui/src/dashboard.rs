use crate::{
    artwork::{Artwork, embedded_cover},
    broker::{PromptBroker, PromptRequest, UiEvent},
    discord::Presence,
    downloads::{DownloadFocus, Downloads, move_row},
    modal::{Modal, PromptKind, PromptReply, insert_paste},
    player::{Audition, Player, PlayerFocus},
    settings::{SettingsPage, fields},
    terminal::TerminalGuard,
    tune::{
        EXCERPT_SECONDS, LAYOUT_ROW, PRESET_ROW, PreparedPreview, TRACK_ROW, Tune, preset_name,
        presets,
    },
};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use musicdl_core::{
    error::{Error, Result},
    prompts::{Choice, MetadataProgress, PromptPort},
    safety::{home_dir, redact},
    settings::Settings,
    store::now_ms,
    types::{HistoryEntry, Job, LibraryTrack, LocalPlaylist},
};
use musicdl_engine::{DownloadFlags, MusicDL};
use musicdl_library::library::{Corrections, available_tracks};
use musicdl_media::{
    audio::TuneOptions,
    lyrics::{PlaybackLyrics, for_playback},
};
use std::{
    collections::HashSet,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    task::{JoinError, JoinSet},
};
use tokio_util::sync::CancellationToken;
use tui_input::{Input, backend::crossterm::EventHandler};

#[cfg(test)]
mod player_tests;

const LIBRARY_FILE_CHECK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Downloads,
    Tune,
    Player,
    Settings,
}
impl Tab {
    pub const ALL: [Self; 4] = [Self::Downloads, Self::Tune, Self::Player, Self::Settings];
    pub fn name(self) -> &'static str {
        match self {
            Self::Downloads => "Downloads",
            Self::Tune => "Tune",
            Self::Player => "Player",
            Self::Settings => "Settings",
        }
    }
}

pub(crate) struct Snapshot {
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub history: Vec<HistoryEntry>,
}

#[derive(Default)]
pub(crate) struct DownloadSnapshot {
    jobs: Vec<Job>,
    history: Vec<HistoryEntry>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LibraryQuery {
    filter: String,
    playlist: Option<String>,
}

#[derive(Clone)]
struct LibraryIndex {
    revision: (u64, i64),
    tracks: Arc<[LibraryTrack]>,
    playlists: Arc<[(LocalPlaylist, i64)]>,
}

pub(crate) struct LibrarySnapshot {
    query: LibraryQuery,
    index: LibraryIndex,
    checked_at: Instant,
    tracks: Arc<[LibraryTrack]>,
}

pub struct Dashboard {
    pub(crate) app: Arc<MusicDL>,
    pub(crate) tab: Tab,
    pub(crate) downloads: Downloads,
    pub(crate) tune: Tune,
    pub(crate) settings: SettingsPage,
    pub(crate) player: Player,
    pub(crate) artwork: Artwork,
    pub(crate) lyrics: Option<PlaybackLyrics>,
    pub(crate) lyrics_task: Option<CancellationToken>,
    pub(crate) lyrics_scroll: usize,
    pub(crate) lyrics_track: Option<String>,
    pub(crate) filter: Input,
    pub(crate) filtering: bool,
    pub(crate) track_row: usize,
    pub(crate) playlist_row: usize,
    pub(crate) playlist: Option<String>,
    pub(crate) player_focus: PlayerFocus,
    pub(crate) player_queue_expanded: bool,
    pub(crate) player_queue_row: usize,
    pub(crate) modal: Option<PromptRequest>,
    pub(crate) metadata: Option<MetadataProgress>,
    pub(crate) message: String,
    pub(crate) update: Option<String>,
    pub(crate) busy: bool,
    pub(crate) snapshot: Snapshot,
    pub(crate) broker: Arc<PromptBroker>,
    library: Option<LibrarySnapshot>,
    input_pending: bool,
    events: mpsc::UnboundedReceiver<UiEvent>,
    tasks: JoinSet<UiEvent>,
    snapshot_pending: bool,
    refresh_requested: bool,
    library_pending: bool,
    library_refresh_requested: bool,
    closing: bool,
}

impl Dashboard {
    pub fn new(app: Arc<MusicDL>, initial_tab: Tab) -> Result<Self> {
        let (sender, events) = mpsc::unbounded_channel();
        let broker = PromptBroker::new(sender, app.operations.clone());
        let settings = app.settings()?;
        let mut player = Player::new(settings.tools.ffmpeg.clone());
        player.set_transition(&settings);
        let tune = Tune::new(&settings);
        Ok(Self {
            app,
            tab: initial_tab,
            downloads: Downloads::default(),
            tune,
            settings: SettingsPage::default(),
            player,
            artwork: Artwork::default(),
            lyrics: None,
            lyrics_task: None,
            lyrics_scroll: 0,
            lyrics_track: None,
            filter: Input::default(),
            filtering: false,
            track_row: 0,
            playlist_row: 0,
            playlist: None,
            player_focus: PlayerFocus::Tracks,
            player_queue_expanded: false,
            player_queue_row: 0,
            modal: None,
            metadata: None,
            message: String::new(),
            update: None,
            busy: false,
            snapshot: Snapshot {
                settings,
                jobs: Vec::new(),
                history: Vec::new(),
            },
            broker,
            library: None,
            input_pending: false,
            events,
            tasks: JoinSet::new(),
            snapshot_pending: false,
            refresh_requested: false,
            library_pending: false,
            library_refresh_requested: false,
            closing: false,
        })
    }
    pub fn tab(&self) -> Tab {
        self.tab
    }
    pub fn input(&self) -> &str {
        self.downloads.input.value()
    }
    pub fn filter(&self) -> &str {
        self.filter.value()
    }
    pub fn message(&self) -> &str {
        &self.message
    }
    pub fn is_busy(&self) -> bool {
        self.busy
    }
    pub fn metadata(&self) -> Option<&MetadataProgress> {
        self.metadata.as_ref()
    }
    pub fn modal(&self) -> Option<&Modal> {
        self.modal.as_ref().map(|r| &r.modal)
    }
    pub fn render(&self, frame: &mut ratatui::Frame<'_>) {
        crate::render::dashboard(frame, self);
    }

    pub fn refresh(&mut self) {
        self.refresh_downloads();
        self.refresh_library();
        if self.tab == Tab::Player {
            self.player.refresh_queue_files();
        }
    }

    fn refresh_downloads(&mut self) {
        if self.closing {
            return;
        }
        if self.snapshot_pending {
            self.refresh_requested = true;
            return;
        }
        self.snapshot_pending = true;
        let app = self.app.clone();
        self.tasks.spawn(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<DownloadSnapshot> {
                Ok(DownloadSnapshot {
                    jobs: app.store.dashboard_jobs()?,
                    history: app.store.history(100)?,
                })
            })
            .await
            .map_err(join_error)
            .and_then(|r| r);
            UiEvent::Snapshot(result)
        });
    }

    fn library_query(&self) -> LibraryQuery {
        LibraryQuery {
            filter: self.filter.value().to_owned(),
            playlist: self.playlist.clone(),
        }
    }

    pub(crate) fn library_ready(&self) -> bool {
        self.library.as_ref().is_some_and(|snapshot| {
            snapshot.query.filter == self.filter.value() && snapshot.query.playlist == self.playlist
        })
    }

    pub(crate) fn library_tracks(&self) -> &[LibraryTrack] {
        self.library
            .as_ref()
            .filter(|_| self.library_ready())
            .map_or(&[], |snapshot| snapshot.tracks.as_ref())
    }

    pub(crate) fn library_playlists(&self) -> &[(LocalPlaylist, i64)] {
        self.library
            .as_ref()
            .map_or(&[], |snapshot| snapshot.index.playlists.as_ref())
    }

    fn refresh_library(&mut self) {
        if self.closing || self.tab != Tab::Player {
            return;
        }
        if self.library_pending {
            self.library_refresh_requested = true;
            return;
        }
        self.library_pending = true;
        let cached = self
            .library
            .as_ref()
            .filter(|_| self.library_ready())
            .map(|snapshot| (snapshot.index.clone(), snapshot.checked_at));
        let app = self.app.clone();
        let query = self.library_query();
        let requested = query.clone();
        self.tasks.spawn(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<Option<LibrarySnapshot>> {
                let current = app.store.library_revision()?;
                let index = match cached {
                    Some((index, checked_at)) if index.revision == current => {
                        if checked_at.elapsed() < LIBRARY_FILE_CHECK_INTERVAL {
                            return Ok(None);
                        }
                        index
                    }
                    _ => {
                        let tracks: Vec<_> = if let Some(id) = &requested.playlist {
                            let needle = requested.filter.to_lowercase();
                            app.store
                                .playlist_tracks(id)?
                                .into_iter()
                                .filter(|track| {
                                    [&track.title, &track.artist, &track.album]
                                        .iter()
                                        .any(|value| value.to_lowercase().contains(&needle))
                                })
                                .collect()
                        } else {
                            app.store.library(&requested.filter)?
                        };
                        LibraryIndex {
                            revision: current,
                            tracks: tracks.into(),
                            playlists: app.store.playlist_counts()?.into(),
                        }
                    }
                };
                // File changes can leave the database revision untouched. Keep the
                // index so an unavailable file can reappear with its original ID.
                let available: Vec<_> = available_tracks(&index.tracks).collect();
                let tracks = if available.len() == index.tracks.len() {
                    Arc::clone(&index.tracks)
                } else {
                    available.into_iter().cloned().collect()
                };
                Ok(Some(LibrarySnapshot {
                    query: requested,
                    index,
                    checked_at: Instant::now(),
                    tracks,
                }))
            })
            .await
            .map_err(join_error)
            .and_then(|r| r);
            UiEvent::Library { query, result }
        });
    }
    pub fn process_pending(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.apply(event);
        }
        while let Some(result) = self.tasks.try_join_next() {
            self.accept_task(result);
        }
    }
    pub async fn pump(&mut self) {
        tokio::select! {
            event=self.events.recv()=>if let Some(event)=event {self.apply(event);},
            task=self.tasks.join_next(),if !self.tasks.is_empty()=>if let Some(task)=task {self.accept_task(task);},
        }
        self.process_pending();
    }
    fn accept_task(&mut self, result: std::result::Result<UiEvent, JoinError>) {
        match result {
            Ok(event) => self.apply(event),
            Err(error) => {
                self.busy = false;
                self.snapshot_pending = false;
                self.library_pending = false;
                self.message = join_error(error).message;
            }
        }
    }
    fn apply(&mut self, event: UiEvent) {
        match event {
            UiEvent::Prompt(request) => {
                if request.reply.is_closed() {
                    return;
                }
                if let Some(previous) = self.modal.take() {
                    let _ = previous.reply.send(Err(Error::cancelled()));
                }
                if self.closing {
                    let _ = request.reply.send(Err(Error::cancelled()));
                } else {
                    self.modal = Some(request);
                }
            }
            UiEvent::Note(message) => self.message = message,
            UiEvent::Update(version) => self.update = version,
            UiEvent::Metadata(progress) => self.metadata = progress,
            UiEvent::Refresh => self.refresh(),
            UiEvent::QueueAction(result) => {
                self.message = result.unwrap_or_else(|error| redact(&error.message));
                self.refresh_downloads();
            }
            UiEvent::SettingsSaved(result) => {
                self.busy = false;
                match result {
                    Ok(settings) => {
                        self.settings.editor = None;
                        self.tune.sync_download_settings(&settings);
                        self.player.set_transition(&settings);
                        self.snapshot.settings = settings;
                        self.message = "Settings saved.".into();
                        self.refresh_downloads();
                    }
                    Err(error) => self.message = redact(&error.message),
                }
            }
            UiEvent::SettingsChecked(checks) => self.settings.show_checks(checks),
            UiEvent::Finished { result, metadata } => {
                self.busy = false;
                if metadata {
                    self.input_pending = false;
                }
                if let Err(error) = result {
                    self.message = if error.is_cancelled() {
                        if metadata {
                            "Metadata loading cancelled.".into()
                        } else {
                            "Operation cancelled.".into()
                        }
                    } else {
                        error.message
                    };
                }
                self.refresh();
            }
            UiEvent::Snapshot(result) => {
                self.snapshot_pending = false;
                match result {
                    Ok(snapshot) => {
                        self.downloads.refresh_selection(
                            &self.snapshot.jobs,
                            &snapshot.jobs,
                            &self.snapshot.history,
                            &snapshot.history,
                        );
                        self.snapshot.jobs = snapshot.jobs;
                        self.snapshot.history = snapshot.history;
                        // Read the in-memory settings now so an older refresh
                        // cannot turn Discord presence back on after a save.
                        match self.app.settings() {
                            Ok(settings) => self.snapshot.settings = settings,
                            Err(error) => self.message = error.message,
                        }
                    }
                    Err(error) => self.message = error.message,
                }
                if std::mem::take(&mut self.refresh_requested) {
                    self.refresh_downloads();
                }
            }
            UiEvent::Library { query, result } => {
                self.library_pending = false;
                let current = query == self.library_query();
                if self.tab == Tab::Player && current {
                    match result {
                        Ok(Some(snapshot)) => self.apply_library(snapshot),
                        Err(error) => self.message = redact(&error.message),
                        Ok(None) => {}
                    }
                }
                if std::mem::take(&mut self.library_refresh_requested) || !current {
                    self.refresh_library();
                }
            }
            UiEvent::Artwork { key, image } => self.artwork.set(key, image),
            UiEvent::Lyrics { cancel, result } => {
                if !cancel.is_cancelled() {
                    self.lyrics = result;
                    self.lyrics_task = None;
                }
            }
            UiEvent::TuneTrack(result) => {
                self.busy = false;
                match result {
                    Ok(Some(track)) => self.select_tune_track(track),
                    Ok(None) => self.message = "Import or download a track before tuning.".into(),
                    Err(error) if !error.is_cancelled() => self.message = redact(&error.message),
                    Err(_) => {}
                }
            }
            UiEvent::TunedPreview { ticket, result } => {
                if self.tab != Tab::Tune
                    || self.tune.preview_task.as_ref().map(|(id, _)| *id) != Some(ticket)
                {
                    return;
                }
                self.tune.preview_task.take();
                match result {
                    Ok(preview) => {
                        let started = self.player.play_excerpt(
                            Audition::Tuned,
                            preview.path,
                            0.0,
                            preview.seconds,
                            Some(preview.staging),
                        );
                        self.record_result(started);
                    }
                    Err(error) => self.message = redact(&error.message),
                }
            }
            UiEvent::ExportDestination(result, track, options) => {
                self.busy = false;
                match result {
                    Ok(path) if !self.closing => self.export_tuned(track, options, path),
                    Err(error) if !error.is_cancelled() => self.message = redact(&error.message),
                    _ => {}
                }
            }
            UiEvent::TuneExported(result) => {
                self.tune.export.take();
                match result {
                    Ok(track) => {
                        self.message = format!("Saved {}", track.path);
                        self.tune.result = Some(track);
                        self.refresh();
                    }
                    Err(error) if error.is_cancelled() => {
                        self.message = "Tune export cancelled.".into()
                    }
                    Err(error) => self.message = redact(&error.message),
                }
            }
        }
    }

    fn apply_library(&mut self, snapshot: LibrarySnapshot) {
        self.track_row = self
            .library_tracks()
            .get(self.track_row)
            .and_then(|track| snapshot.tracks.iter().position(|item| item.id == track.id))
            .unwrap_or(0);
        if let Some(playlist) = self.highlighted_playlist() {
            self.playlist_row = snapshot
                .index
                .playlists
                .iter()
                .position(|(item, _)| item.id == playlist.id)
                .map_or(0, |row| row + 1);
        }
        self.library = Some(snapshot);
    }
    fn work(&mut self, metadata: bool, task: impl Future<Output = Result<()>> + Send + 'static) {
        if self.closing || self.busy {
            return;
        }
        self.busy = true;
        self.input_pending = metadata;
        self.tasks.spawn(async move {
            UiEvent::Finished {
                result: task.await,
                metadata,
            }
        });
    }

    /// Returns true when the user requests shutdown. Work continues independently.
    pub fn handle(&mut self, event: Event) -> bool {
        if let Event::Key(key) = &event {
            if key.kind == KeyEventKind::Release {
                return false;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return true;
            }
        }
        if let Some(request) = &mut self.modal {
            if let Some(reply) = request.modal.handle(&event)
                && let Some(request) = self.modal.take()
            {
                let _ = request.reply.send(reply);
            }
            return false;
        }
        if let Event::Key(key) = &event
            && let KeyCode::F(number @ 1..=4) = key.code
        {
            self.switch_to(Tab::ALL[usize::from(number - 1)]);
            return false;
        }
        if self.tab == Tab::Settings && self.settings.editor.is_some() {
            if !self.busy {
                self.edit_setting(&event);
            }
            return false;
        }
        if self.tab == Tab::Tune
            && let Some(picker) = &mut self.tune.preset_picker
        {
            if let Some(reply) = picker.handle(&event) {
                self.tune.preset_picker = None;
                if let Ok(PromptReply::Text(name)) = reply
                    && let Some((_, gains)) = presets(self.tune.options.equalizer.gains)
                        .iter()
                        .find(|(preset, _)| *preset == name)
                {
                    self.stop_audition();
                    self.tune.options.equalizer.gains = *gains;
                }
            }
            return false;
        }
        if let Event::Paste(text) = &event {
            if self.tab == Tab::Downloads && !self.busy {
                self.downloads.focus = DownloadFocus::Input;
                insert_paste(&mut self.downloads.input, text);
            } else if self.filtering {
                insert_paste(&mut self.filter, text);
                self.refresh_library();
            }
            return false;
        }
        let Event::Key(key) = &event else {
            return false;
        };
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let backward =
                key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
            self.filtering = false;
            match self.tab {
                Tab::Downloads => self.downloads.move_focus(backward),
                Tab::Tune => self.tune.move_focus(backward),
                Tab::Player => {
                    self.player_focus =
                        self.player_focus.step(backward, self.player_queue_expanded);
                }
                Tab::Settings => self
                    .settings
                    .move_selection(backward, &self.snapshot.settings),
            }
            return false;
        }
        if key.code == KeyCode::Esc {
            if self.tab == Tab::Settings && self.settings.checks.take().is_some() {
                return false;
            }
            if self.input_pending {
                self.app.cancel_input();
                self.message = "Cancelling metadata retrieval…".into();
            } else {
                self.filtering = false;
                match self.tab {
                    Tab::Downloads => self.downloads.focus = DownloadFocus::Input,
                    Tab::Tune => self.stop_audition(),
                    Tab::Player => {
                        if self.player_focus == PlayerFocus::Queue {
                            self.player_queue_expanded = false;
                        }
                        self.player_focus = PlayerFocus::Tracks;
                    }
                    Tab::Settings => {}
                }
            }
            return false;
        }
        if self.filtering {
            if key.code == KeyCode::Enter {
                self.filtering = false;
                self.track_row = 0;
            } else {
                self.filter.handle_event(&event);
                self.refresh_library();
            }
            return false;
        }
        if self.tab == Tab::Downloads && self.downloads.focus == DownloadFocus::Input {
            if !self.busy {
                if key.code == KeyCode::Enter {
                    let value = self.downloads.input.value().to_owned();
                    if !value
                        .trim_matches(musicdl_core::safety::js_space)
                        .is_empty()
                    {
                        self.downloads.input.reset();
                        let app = self.app.clone();
                        let broker = self.broker.clone();
                        self.work(true, async move {
                            app.download_input(&value, DownloadFlags::default(), broker)
                                .await
                                .map(|_| ())
                        });
                    }
                } else {
                    self.downloads.input.handle_event(&event);
                }
            }
            return false;
        }
        if key.code == KeyCode::Char('q') {
            return true;
        }
        match self.tab {
            Tab::Downloads => self.handle_downloads(key.code),
            Tab::Tune => self.handle_tune(key.code),
            Tab::Player => self.handle_player(key.code),
            Tab::Settings => self.handle_settings(key.code),
        }
        false
    }

    fn switch_to(&mut self, tab: Tab) {
        if self.tab == Tab::Tune && tab != Tab::Tune {
            self.stop_audition();
            self.tune.preset_picker = None;
        }
        if tab != Tab::Settings {
            self.settings.editor = None;
        }
        self.tab = tab;
        self.filtering = false;
        self.refresh_library();
        self.update_player_media();
    }

    fn handle_settings(&mut self, key: KeyCode) {
        match key {
            KeyCode::Up | KeyCode::Down => self
                .settings
                .move_selection(key == KeyCode::Up, &self.snapshot.settings),
            KeyCode::Enter
                if !self.busy && !self.settings.checking && self.settings.checks.is_none() =>
            {
                self.message.clear();
                if let Some(field) = fields(&self.snapshot.settings).get(self.settings.row) {
                    match self.app.settings() {
                        Ok(config) => self.settings.editor = Some(field.editor(&config)),
                        Err(error) => self.message = redact(&error.message),
                    }
                } else {
                    self.settings.checking = true;
                    let app = self.app.clone();
                    let config = self.snapshot.settings.clone();
                    self.tasks.spawn(async move {
                        UiEvent::SettingsChecked(
                            musicdl_engine::doctor::doctor(
                                app.runner.clone(),
                                &config,
                                app.operations.clone(),
                            )
                            .await,
                        )
                    });
                }
            }
            _ => {}
        }
    }

    fn edit_setting(&mut self, event: &Event) {
        let Some(reply) = self
            .settings
            .editor
            .as_mut()
            .and_then(|editor| editor.handle(event))
        else {
            return;
        };
        let Ok(reply) = reply else {
            self.settings.editor = None;
            self.message.clear();
            return;
        };
        let Some(field) = fields(&self.snapshot.settings).get(self.settings.row) else {
            self.settings.editor = None;
            return;
        };
        match field.patch(reply) {
            Ok(patch) => {
                self.busy = true;
                self.message.clear();
                let app = self.app.clone();
                self.tasks.spawn(async move {
                    UiEvent::SettingsSaved(
                        tokio::task::spawn_blocking(move || {
                            app.update_config(patch)?;
                            app.settings()
                        })
                        .await
                        .map_err(join_error)
                        .and_then(|result| result),
                    )
                });
            }
            Err(error) => self.message = error.message,
        }
    }

    fn handle_downloads(&mut self, key: KeyCode) {
        if matches!(key, KeyCode::Up | KeyCode::Down) {
            self.downloads.move_row(
                key == KeyCode::Up,
                &self.snapshot.jobs,
                &self.snapshot.history,
            );
            return;
        }
        if self.downloads.focus == DownloadFocus::Recent {
            if key == KeyCode::Enter
                && let Some(entry) = self.snapshot.history.get(self.downloads.recent_row)
            {
                self.message = redact(&entry.message);
            }
            return;
        }
        let Some(job) = self.downloads.selected_job(&self.snapshot.jobs).cloned() else {
            return;
        };
        let app = self.app.clone();
        match key {
            KeyCode::Char('c')
                if matches!(
                    job.status.as_str(),
                    "queued" | "retrying" | "downloading" | "processing"
                ) =>
            {
                self.tasks.spawn(async move {
                    let result = app.manager.cancel(&job.id).await;
                    UiEvent::QueueAction(result.map(|_| format!("Cancelled {}.", job.track.title)))
                });
            }
            KeyCode::Char('r') if matches!(job.status.as_str(), "failed" | "cancelled") => {
                self.tasks.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || app.manager.retry(&job.id))
                        .await
                        .map_err(join_error)
                        .and_then(|result| result);
                    UiEvent::QueueAction(result.map(|_| "Queued for retry.".into()))
                });
            }
            KeyCode::Enter => {
                self.message = job.error.as_deref().map(redact).unwrap_or_default();
            }
            _ => {}
        }
    }

    fn handle_player(&mut self, key: KeyCode) {
        let app = self.app.clone();
        let broker = self.broker.clone();
        let result = match key {
            KeyCode::Up | KeyCode::Down => {
                let previous = key == KeyCode::Up;
                match self.player_focus {
                    PlayerFocus::Tracks => {
                        let len = self.library_tracks().len();
                        move_row(&mut self.track_row, previous, len);
                    }
                    PlayerFocus::Playlists => {
                        let len = self.library_playlists().len() + 1;
                        move_row(&mut self.playlist_row, previous, len);
                    }
                    PlayerFocus::Transport => {}
                    PlayerFocus::Queue => {
                        let len = self.player.upcoming_at(&self.player.snapshot()).len();
                        self.player_queue_row = self.player_queue_row.min(len.saturating_sub(1));
                        move_row(&mut self.player_queue_row, previous, len);
                    }
                }
                return;
            }
            KeyCode::Enter => match self.player_focus {
                PlayerFocus::Tracks => self.play_selected_track(),
                PlayerFocus::Playlists => {
                    let selected = self
                        .highlighted_playlist()
                        .map(|playlist| playlist.id.clone());
                    self.playlist = selected;
                    self.player_focus = PlayerFocus::Tracks;
                    self.track_row = 0;
                    self.filter.reset();
                    self.refresh_library();
                    return;
                }
                PlayerFocus::Transport => self.player.toggle(),
                PlayerFocus::Queue => return,
            },
            KeyCode::Char(' ') if self.player.track().is_some() => self.player.toggle(),
            KeyCode::Char(' ') => self.play_selected_track(),
            KeyCode::Left => self.player.seek(-5.0),
            KeyCode::Right => self.player.seek(5.0),
            KeyCode::Char('[') => self.player.skip(true),
            KeyCode::Char(']') => self.player.skip(false),
            KeyCode::Char('u') => {
                self.player_queue_expanded = !self.player_queue_expanded;
                self.player_queue_row = 0;
                self.player_focus = if self.player_queue_expanded {
                    PlayerFocus::Queue
                } else {
                    PlayerFocus::Tracks
                };
                return;
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                if let Some(PlaybackLyrics::Plain(text)) = &self.lyrics {
                    self.lyrics_scroll = if key == KeyCode::PageUp {
                        self.lyrics_scroll.saturating_sub(4)
                    } else {
                        (self.lyrics_scroll + 4).min(text.lines().count().saturating_sub(1))
                    };
                }
                return;
            }
            KeyCode::Char('-' | '+' | '=') => {
                self.player
                    .change_volume(if key == KeyCode::Char('-') { -5 } else { 5 });
                return;
            }
            KeyCode::Char('s') => {
                self.player.stop();
                self.update_player_media();
                return;
            }
            KeyCode::Char('/') => {
                self.filtering = true;
                self.player_focus = PlayerFocus::Tracks;
                return;
            }
            KeyCode::Char('i') => {
                self.work(false, library_action(app, broker, None));
                return;
            }
            KeyCode::Char('d') => {
                if let Some(track) = self.library_tracks().get(self.track_row).cloned() {
                    self.work(false, library_action(app, broker, Some(track)));
                }
                return;
            }
            KeyCode::Char('m') => {
                let playlist = self.highlighted_playlist().cloned().or_else(|| {
                    self.library_playlists()
                        .iter()
                        .find(|(playlist, _)| {
                            self.playlist.as_deref() == Some(playlist.id.as_str())
                        })
                        .map(|(playlist, _)| playlist.clone())
                });
                self.work(false, playlist_action(app, broker, playlist));
                return;
            }
            KeyCode::Char('t') => {
                if let Some(track) = self.library_tracks().get(self.track_row).cloned() {
                    self.select_tune_track(track);
                    self.switch_to(Tab::Tune);
                }
                return;
            }
            _ => return,
        };
        self.record_result(result);
        self.update_player_media();
    }

    fn play_selected_track(&mut self) -> Result<()> {
        if let Some(snapshot) = self.library.as_ref().filter(|_| self.library_ready())
            && let Some(track) = snapshot.tracks.get(self.track_row)
            && let Some(index) = snapshot
                .index
                .tracks
                .iter()
                .position(|entry| entry.id == track.id)
        {
            self.player
                .play_tracks(snapshot.index.tracks.clone(), index)?;
            self.player.refresh_queue_files();
            self.player_queue_row = 0;
        }
        Ok(())
    }

    fn highlighted_playlist(&self) -> Option<&LocalPlaylist> {
        self.playlist_row
            .checked_sub(1)
            .and_then(|row| self.library_playlists().get(row))
            .map(|(playlist, _)| playlist)
    }

    fn select_tune_track(&mut self, track: LibraryTrack) {
        self.stop_audition();
        self.tune.select_track(track);
        self.message.clear();
    }

    fn handle_tune(&mut self, key: KeyCode) {
        match key {
            KeyCode::Up | KeyCode::Down => self.tune.move_focus(key == KeyCode::Up),
            KeyCode::Left | KeyCode::Right => {
                self.stop_audition();
                self.tune.adjust(key == KeyCode::Left);
            }
            KeyCode::Enter if self.tune.field == TRACK_ROW && !self.busy => {
                self.busy = true;
                let app = self.app.clone();
                let broker = self.broker.clone();
                let current = self.tune.track.as_ref().map(|track| track.id.clone());
                self.tasks.spawn(async move {
                    UiEvent::TuneTrack(choose_tune_track(app, broker, current).await)
                });
            }
            KeyCode::Enter if self.tune.field == PRESET_ROW => {
                let equalizer = self.tune.options.equalizer;
                let names: Vec<_> = presets(equalizer.gains)
                    .iter()
                    .map(|&(name, _)| (name, name))
                    .collect();
                self.tune.preset_picker = Some(Modal::new(
                    PromptKind::Select,
                    "EQ presets".into(),
                    choices(&names),
                    preset_name(equalizer).into(),
                    Vec::new(),
                ));
            }
            KeyCode::Enter if self.tune.field == LAYOUT_ROW => {
                self.stop_audition();
                self.tune.switch_layout();
            }
            KeyCode::Char('r') => {
                self.stop_audition();
                self.tune.reset_eq();
            }
            KeyCode::Char('o' | 'p') => self.start_audition(key == KeyCode::Char('p')),
            KeyCode::Char('a') => {
                let eq = self.tune.options.equalizer;
                let result = self.player.set_equalizer(eq);
                self.message = match result {
                    Ok(()) => format!("Player EQ set to {}.", preset_name(eq)),
                    Err(error) => redact(&error.message),
                };
            }
            KeyCode::Char('e') => self.choose_export_destination(),
            KeyCode::Char('s') if !self.busy => {
                let options = &self.tune.options;
                let result = options.validated_tuning().and_then(|tuning| {
                    self.app
                        .update_config(serde_json::json!({"format":options.format,"tuning":tuning}))
                });
                self.message = match result {
                    Ok(()) => {
                        self.tune.mark_saved();
                        "Saved Tune settings for future downloads.".into()
                    }
                    Err(error) => redact(&error.message),
                };
            }
            KeyCode::Char('x') => {
                if let Some(cancel) = &self.tune.export {
                    cancel.cancel();
                }
            }
            _ => {}
        }
    }

    fn stop_audition(&mut self) {
        self.tune.cancel_preview();
        self.player.stop_audition();
    }

    fn start_audition(&mut self, tuned: bool) {
        let Some(track) = self.tune.track.clone() else {
            self.message = "Choose a track to preview.".into();
            return;
        };
        self.tune.cancel_preview();
        self.player.hold_for_audition();
        let limit = if track.duration.is_finite() && track.duration > 0.0 {
            track.duration.min(EXCERPT_SECONDS)
        } else {
            EXCERPT_SECONDS
        };
        let snapshot = self.player.snapshot();
        let start = if self
            .player
            .track_at(&snapshot)
            .is_some_and(|playing| playing.id == track.id)
            && track.duration.is_finite()
        {
            self.player
                .position_at(&snapshot)
                .clamp(0.0, (track.duration - limit).max(0.0))
        } else {
            0.0
        };
        self.message.clear();
        if !tuned {
            let result = self.player.play_excerpt(
                Audition::Original,
                PathBuf::from(&track.path),
                start,
                limit,
                None,
            );
            self.record_result(result);
            return;
        }
        let cancel = self.app.operations.child_token();
        let ticket = self.tune.begin_preview(cancel.clone());
        let audio = self.app.audio.clone();
        let options = self.tune.options.clone();
        self.tasks.spawn(async move {
            let result = async {
                let staging = tempfile::Builder::new()
                    .prefix(".musicdl-audition-")
                    .tempdir()?;
                let path = audio
                    .tune_preview(
                        Path::new(&track.path),
                        staging.path(),
                        &options,
                        start,
                        limit,
                        cancel,
                    )
                    .await?;
                Ok(PreparedPreview {
                    path,
                    staging,
                    seconds: limit,
                })
            }
            .await;
            UiEvent::TunedPreview { ticket, result }
        });
    }

    fn choose_export_destination(&mut self) {
        if self.tune.export.is_some() || self.busy {
            return;
        }
        let Some(track) = self.tune.track.clone() else {
            self.message = "Choose a track to export.".into();
            return;
        };
        self.busy = true;
        let broker = self.broker.clone();
        let options = self.tune.options.clone();
        let previous_path = self.tune.export_path.clone();
        self.tasks.spawn(async move {
            let result = async {
                let default = previous_path
                    .map(Ok)
                    .unwrap_or_else(|| home_dir().map(|home| home.join("Music/MusicDL/Exports")))?;
                let path = broker
                    .text("Folder for the tuned copy", &default.to_string_lossy())
                    .await?;
                if path.trim().is_empty() {
                    return Err(Error::new("PATH", "Choose a folder for the tuned copy."));
                }
                Ok(PathBuf::from(path.trim()))
            }
            .await;
            UiEvent::ExportDestination(result, track, options)
        });
    }

    fn export_tuned(&mut self, track: LibraryTrack, options: TuneOptions, folder: PathBuf) {
        let app = self.app.clone();
        let cancel = app.operations.child_token();
        self.tune.export = Some(cancel.clone());
        self.tune.export_path = Some(folder.clone());
        self.tune.result = None;
        self.message = format!("Exporting {}…", track.title);
        self.tasks.spawn(async move {
            UiEvent::TuneExported(
                app.library
                    .export_tuned(&track.id, &options, &folder, cancel)
                    .await,
            )
        });
    }

    fn record_result(&mut self, result: Result<()>) {
        if let Err(error) = result {
            self.message = redact(&error.message);
        }
    }

    fn update_player_media(&mut self) {
        if self.tab != Tab::Player {
            return;
        }
        let track = self.player.track();
        if let Some((key, cancel)) = self.artwork.request(track, &self.app.operations)
            && let Some(track) = track
        {
            let runner = self.app.runner.clone();
            let ffmpeg = self.snapshot.settings.tools.ffmpeg.clone();
            let file = PathBuf::from(&track.path);
            self.tasks.spawn(async move {
                let image = embedded_cover(runner.as_ref(), &ffmpeg, &file, cancel).await;
                UiEvent::Artwork { key, image }
            });
        }
        let path = track.map(|track| track.path.as_str());
        if self.lyrics_track.as_deref() != path {
            self.lyrics_track = path.map(str::to_owned);
            if let Some(cancel) = self.lyrics_task.take() {
                cancel.cancel();
            }
            self.lyrics = None;
            self.lyrics_scroll = 0;
            if let Some(track) = track.cloned() {
                let cancel = self.app.operations.child_token();
                self.lyrics_task = Some(cancel.clone());
                self.tasks.spawn(async move {
                    let result = for_playback(&track, cancel.clone()).await;
                    UiEvent::Lyrics { cancel, result }
                });
            }
        }
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.closing = true;
        self.app.operations.cancel();
        self.app.cancel_input();
        self.tune.cancel_preview();
        self.player.shutdown().await;
        if let Some(request) = self.modal.take() {
            let _ = request.reply.send(Err(Error::cancelled()));
        }
        while self.tasks.join_next().await.is_some() {}
        self.app.manager.stop().await
    }
}

pub(crate) fn choices(values: &[(&str, &str)]) -> Vec<Choice> {
    values
        .iter()
        .map(|(value, label)| Choice {
            value: (*value).into(),
            label: (*label).into(),
            hint: None,
        })
        .collect()
}
fn join_error(error: JoinError) -> Error {
    Error::new("UI", format!("Background work failed: {error}"))
}

async fn choose_tune_track(
    app: Arc<MusicDL>,
    broker: Arc<PromptBroker>,
    selected: Option<String>,
) -> Result<Option<LibraryTrack>> {
    let tracks = tokio::task::spawn_blocking(move || app.store.library(""))
        .await
        .map_err(join_error)??;
    if tracks.is_empty() {
        return Ok(None);
    }
    let choices = tracks
        .iter()
        .map(|track| Choice {
            value: track.id.clone(),
            label: format!("{} — {}", track.title, track.artist),
            hint: Some(track.codec.to_uppercase()),
        })
        .collect::<Vec<_>>();
    let id = broker
        .select("Track to tune", &choices, selected.as_deref())
        .await?;
    Ok(tracks.into_iter().find(|track| track.id == id))
}

async fn playlist_action(
    app: Arc<MusicDL>,
    broker: Arc<PromptBroker>,
    playlist: Option<LocalPlaylist>,
) -> Result<()> {
    let choice = broker
        .select(
            "Playlists",
            &choices(&[
                ("new", "Create playlist"),
                ("manage", "Manage selected playlist"),
                ("import", "Import M3U / M3U8"),
            ]),
            None,
        )
        .await?;
    match choice.as_str() {
        "new" => {
            let name = broker.text("Playlist name", "").await?;
            let playlist = app.playlists.create(&name)?;
            broker.note(&format!("Created {}.", playlist.name));
        }
        "import" => {
            let file = broker.text("M3U8 file path", "").await?;
            let name = broker.text("Playlist name", "").await?;
            let result = app
                .playlists
                .import(Path::new(&file), &name, &app.library)
                .await?;
            broker.note(&format!(
                "Imported {}; {} missing, {} rejected entries.",
                result.playlist.name,
                result.missing.len(),
                result.rejected.len()
            ));
        }
        _ => {
            if let Some(playlist) = playlist {
                let action = broker
                    .select(
                        &playlist.name,
                        &choices(&[
                            ("tracks", "Choose playlist tracks"),
                            ("rename", "Rename"),
                            ("export", "Export M3U8"),
                            ("delete", "Delete playlist"),
                        ]),
                        None,
                    )
                    .await?;
                match action.as_str() {
                    "rename" => {
                        app.playlists.rename(
                            &playlist.id,
                            &broker.text("New name", &playlist.name).await?,
                        )?;
                    }
                    "delete" => {
                        if broker
                            .confirm(
                                &format!("Delete “{}”? Audio files are retained.", playlist.name),
                                false,
                            )
                            .await?
                        {
                            app.playlists.delete(&playlist.id)?;
                        }
                    }
                    "tracks" => {
                        let current = app.store.playlist_tracks(&playlist.id)?;
                        let existing = current.iter().map(|t| t.id.clone()).collect::<HashSet<_>>();
                        let mut ordered = current.clone();
                        ordered.extend(
                            app.store
                                .library("")?
                                .into_iter()
                                .filter(|t| !existing.contains(&t.id)),
                        );
                        let options = ordered
                            .iter()
                            .map(|t| Choice {
                                value: t.id.clone(),
                                label: format!("{} — {}", t.title, t.artist),
                                hint: None,
                            })
                            .collect::<Vec<_>>();
                        let selected = broker
                            .multiselect(
                                "Choose playlist tracks (current order is preserved)",
                                &options,
                                &current.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                            )
                            .await?;
                        app.store.set_playlist_tracks(&playlist.id, &selected)?;
                    }
                    "export" => {
                        let file = broker.text("Output .m3u8 path", "").await?;
                        app.playlists
                            .export(&playlist.id, Path::new(&file), true)
                            .await?;
                        broker.note("Exported playlist with relative paths.");
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

async fn library_action(
    app: Arc<MusicDL>,
    broker: Arc<PromptBroker>,
    track: Option<LibraryTrack>,
) -> Result<()> {
    let Some(track) = track else {
        let file = broker.text("Directory or audio file to index", "").await?;
        let result = app
            .library
            .import(Path::new(&file), None, app.operations.clone(), None)
            .await?;
        broker.note(&format!(
            "Indexed {} tracks · {} skipped/errors.",
            result.tracks.len(),
            result.errors.len()
        ));
        return Ok(());
    };
    let info = app
        .audio
        .probe(Path::new(&track.path), app.operations.clone())
        .await?;
    broker.note(&format!(
        "{}\n{} · {:.0} kb/s · {} · artwork {}",
        track.path,
        info.codec,
        info.bitrate,
        crate::render::time(Some(info.duration)),
        if info.has_artwork {
            "embedded"
        } else {
            "absent"
        }
    ));
    let action = broker
        .select(
            &format!("{} — {}", track.title, track.artist),
            &choices(&[
                ("done", "Done"),
                ("edit", "Correct indexed metadata"),
                ("playlist", "Add to a playlist"),
            ]),
            None,
        )
        .await?;
    if action == "edit" {
        let title = broker.text("Title", &track.title).await?;
        let artist = broker.text("Artist", &track.artist).await?;
        let album = broker.text("Album", &track.album).await?;
        app.library
            .correct(
                &track.id,
                Corrections {
                    title: Some(title),
                    artist: Some(artist),
                    album: Some(album),
                },
                false,
            )
            .await?;
        broker.note("Updated library metadata. Use musicdl library edit --write-tags to also write the audio file.");
    }
    if action == "playlist" {
        let options = app
            .store
            .playlists()?
            .iter()
            .map(|p| Choice {
                value: p.id.clone(),
                label: p.name.clone(),
                hint: None,
            })
            .collect::<Vec<_>>();
        let id = broker.select("Choose playlist", &options, None).await?;
        app.playlists.add(&id, &[track.id])?;
        broker.note("Added track to playlist.");
    }
    Ok(())
}

pub async fn launch_dashboard(
    app: Arc<MusicDL>,
    initial_tab: Tab,
    update: impl std::future::Future<Output = Option<String>> + Send + 'static,
) -> Result<()> {
    let (_guard, mut terminal) = TerminalGuard::enter()?;
    let mut dashboard = Dashboard::new(app.clone(), initial_tab)?;
    let mut presence = Presence::start(app.store.clone());
    let mut handoffs = dashboard.player.subscribe_handoffs();
    dashboard.artwork.detect_ghostty();
    dashboard.refresh();
    let cancel = app.operations.clone();
    dashboard.tasks.spawn(async move {
        let version = tokio::select! {
            _ = cancel.cancelled() => None,
            version = update => version,
        };
        UiEvent::Update(version)
    });
    let manager = app.manager.clone();
    dashboard.tasks.spawn(async move {
        if let Err(error) = manager.start().await {
            UiEvent::Note(error.message)
        } else {
            UiEvent::Refresh
        }
    });
    let mut input = EventStream::new();
    let mut changes = app.manager.subscribe();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut rate_tick = tokio::time::interval(Duration::from_secs(1));
    rate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut playback_tick = tokio::time::interval(Duration::from_millis(100));
    playback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let termination = termination();
    tokio::pin!(termination);
    let result=async {
        loop {
            presence.sync(&dashboard.snapshot.settings, &dashboard.player);
            terminal.draw(|frame|dashboard.render(frame))?;
            tokio::select! {
                _=app.operations.cancelled()=>break,
                _=&mut termination=>break,
                event=input.next()=>match event {Some(Ok(event))=>if dashboard.handle(event){break;},Some(Err(error))=>return Err(Error::from(error)),None=>break},
                event=dashboard.events.recv()=>if let Some(event)=event {dashboard.apply(event);},
                task=dashboard.tasks.join_next(),if !dashboard.tasks.is_empty()=>if let Some(task)=task {dashboard.accept_task(task);},
                changed=changes.changed()=>if changed.is_ok(){dashboard.refresh_downloads();},
                handoff=handoffs.recv()=>if let Some(handoff)=handoff {
                    presence.handoff(&dashboard.snapshot.settings, &dashboard.player, handoff);
                    while let Ok(handoff) = handoffs.try_recv() {
                        presence.handoff(&dashboard.snapshot.settings, &dashboard.player, handoff);
                    }
                    dashboard.update_player_media();
                },
                _=tick.tick()=>{
                    let advanced = dashboard.player.advance_finished();
                    dashboard.record_result(advanced);
                    dashboard.update_player_media();
                    dashboard.refresh();
                },
                _=rate_tick.tick()=>dashboard.downloads.record_speed(&dashboard.snapshot.jobs, now_ms()),
                _=playback_tick.tick(), if dashboard.tab == Tab::Player && dashboard.player.track().is_some()=>{dashboard.update_player_media();},
            }
        }
        Ok(())
    }.await;
    presence.shutdown().await;
    let stopped = dashboard.shutdown().await;
    result.and(stopped)
}

async fn termination() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
