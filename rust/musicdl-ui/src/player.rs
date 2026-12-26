use futures_util::FutureExt;
use musicdl_core::{
    error::Result,
    settings::{Settings, TrackTransition},
    types::LibraryTrack,
};
use musicdl_media::audio::Equalizer;
use musicdl_playback::{
    Playback, PlaybackQueue, PlaybackSnapshot, PlaybackStatus, QueuePosition, TrackCursor,
    TrackHandoff, track_file_missing,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinHandle};

const QUEUE_FILE_CHECK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Audition {
    Original,
    Tuned,
}

pub(crate) struct Player {
    output: Playback,
    queue: Arc<[LibraryTrack]>,
    playback_queue: Arc<PlaybackQueue>,
    missing_files: Vec<bool>,
    checked_at: Option<Instant>,
    file_check: Option<JoinHandle<Vec<bool>>>,
    transition: TrackTransition,
    crossfade_seconds: u8,
    index: Option<usize>,
    skipping_backward: bool,
    paused_position: Option<f64>,
    pub audition: Option<Audition>,
    pub equalizer: Equalizer,
    pub volume: u8,
}

impl Player {
    pub fn new(ffmpeg: String) -> Self {
        let mut output = Playback::new(ffmpeg);
        let volume = 75;
        output.set_volume(volume);
        Self {
            output,
            queue: Arc::default(),
            playback_queue: Arc::default(),
            missing_files: Vec::new(),
            checked_at: None,
            file_check: None,
            transition: TrackTransition::Off,
            crossfade_seconds: 5,
            index: None,
            skipping_backward: false,
            paused_position: None,
            audition: None,
            equalizer: Equalizer::default(),
            volume,
        }
    }

    pub fn set_transition(&mut self, settings: &Settings) {
        self.transition = settings.track_transition;
        self.crossfade_seconds = settings.crossfade_seconds;
    }

    pub(crate) fn index_at(&self, snapshot: &PlaybackSnapshot) -> Option<usize> {
        snapshot.track_index.or(self.index)
    }

    pub fn track(&self) -> Option<&LibraryTrack> {
        self.track_at(&self.snapshot())
    }

    pub fn track_at(&self, snapshot: &PlaybackSnapshot) -> Option<&LibraryTrack> {
        self.index_at(snapshot)
            .and_then(|index| self.queue.get(index))
    }

    pub fn upcoming_at(&self, snapshot: &PlaybackSnapshot) -> Vec<&LibraryTrack> {
        let start = self
            .index_at(snapshot)
            .map_or(self.queue.len(), |index| index + 1);
        self.queue
            .iter()
            .enumerate()
            .skip(start)
            .filter(|(index, _)| !self.missing_files.get(*index).copied().unwrap_or(false))
            .map(|(_, track)| track)
            .collect()
    }

    pub fn refresh_queue_files(&mut self) {
        if let Some(check) = &mut self.file_check {
            if let Some(result) = check.now_or_never() {
                self.file_check = None;
                if let Ok(missing) = result {
                    self.missing_files = missing;
                }
            }
        } else if !self.queue.is_empty()
            && self
                .checked_at
                .is_none_or(|time| time.elapsed() >= QUEUE_FILE_CHECK_INTERVAL)
        {
            let queue = Arc::clone(&self.queue);
            self.checked_at = Some(Instant::now());
            self.file_check = Some(tokio::task::spawn_blocking(move || {
                queue
                    .iter()
                    .map(|track| track_file_missing(Path::new(&track.path)))
                    .collect()
            }));
        }
    }

    fn reset_queue_file_check(&mut self) {
        if let Some(check) = self.file_check.take() {
            check.abort();
        }
        self.checked_at = None;
        self.missing_files.clear();
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.output.snapshot()
    }

    pub fn subscribe_handoffs(&mut self) -> mpsc::UnboundedReceiver<TrackHandoff> {
        self.output.subscribe_handoffs()
    }

    pub fn cursor(&self, snapshot: &PlaybackSnapshot) -> Option<TrackCursor> {
        self.output.cursor(snapshot.track_index)
    }

    pub fn rendered_through(&self) -> Option<QueuePosition> {
        self.playback_queue.rendered_through()
    }

    pub fn handoff_track(&self, handoff: &TrackHandoff) -> Option<&LibraryTrack> {
        (self.audition.is_none() && self.output.owns_cursor(&handoff.cursor))
            .then(|| self.queue.get(handoff.index))
            .flatten()
    }

    pub fn status_at(&self, snapshot: &PlaybackSnapshot) -> PlaybackStatus {
        if self.paused_position.is_some() {
            PlaybackStatus::Paused
        } else if self.audition.is_some() {
            PlaybackStatus::Idle
        } else {
            snapshot.status
        }
    }

    pub fn position_at(&self, snapshot: &PlaybackSnapshot) -> f64 {
        self.paused_position.unwrap_or(snapshot.position)
    }

    pub fn play_tracks(&mut self, tracks: Arc<[LibraryTrack]>, index: usize) -> Result<()> {
        if tracks.get(index).is_none() {
            return Ok(());
        }
        let paths = tracks
            .iter()
            .map(|track| PathBuf::from(&track.path))
            .collect();
        let playback_queue = Arc::new(PlaybackQueue::new(paths));
        let filter = self.equalizer.filter()?;
        self.play_from(playback_queue.clone(), index, 0.0, filter, false)?;
        self.reset_queue_file_check();
        self.queue = tracks;
        self.playback_queue = playback_queue;
        self.index = Some(index);
        self.skipping_backward = false;
        self.paused_position = None;
        self.audition = None;
        Ok(())
    }

    fn play_from(
        &mut self,
        queue: Arc<PlaybackQueue>,
        index: usize,
        offset: f64,
        filter: Option<String>,
        paused: bool,
    ) -> Result<()> {
        let fade = match self.transition {
            TrackTransition::Off | TrackTransition::Gapless => 0,
            TrackTransition::Crossfade | TrackTransition::Smart => self.crossfade_seconds,
        };
        self.output.play_queue(
            queue,
            index,
            offset,
            filter,
            paused,
            (self.transition, fade),
        )
    }

    fn start(&mut self, index: usize, offset: f64, paused: bool) -> Result<()> {
        let filter = self.equalizer.filter()?;
        self.play_from(self.playback_queue.clone(), index, offset, filter, paused)?;
        self.index = Some(index);
        self.skipping_backward = false;
        self.paused_position = None;
        Ok(())
    }

    pub fn toggle(&mut self) -> Result<()> {
        let snapshot = self.snapshot();
        let Some(index) = self.index_at(&snapshot) else {
            return Ok(());
        };
        if let Some(position) = self.paused_position {
            return self.start(index, position, false);
        }
        match self.status_at(&snapshot) {
            PlaybackStatus::Playing | PlaybackStatus::Loading => self.output.set_paused(true),
            PlaybackStatus::Paused if self.output.resume_needs_rebuffer() => {
                return self.start(index, self.position_at(&snapshot), false);
            }
            PlaybackStatus::Paused => self.output.set_paused(false),
            _ => return self.start(index, 0.0, false),
        }
        Ok(())
    }

    pub fn skip(&mut self, backward: bool) -> Result<()> {
        self.skip_available(backward).map(|_| ())
    }

    fn skip_available(&mut self, backward: bool) -> Result<bool> {
        let snapshot = self.snapshot();
        let Some(index) = self.index_at(&snapshot) else {
            return Ok(false);
        };
        let found = |next: &usize| !track_file_missing(Path::new(&self.queue[*next].path));
        let target = if backward {
            (0..index).rev().find(found)
        } else {
            (index + 1..self.queue.len()).find(found)
        };
        if let Some(next) = target {
            self.start(next, 0.0, false)?;
            self.skipping_backward = backward;
        }
        Ok(target.is_some())
    }

    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        let snapshot = self.snapshot();
        let Some(index) = self.index_at(&snapshot) else {
            return Ok(());
        };
        let position = (self.position_at(&snapshot) + seconds).max(0.0);
        let limit = self.queue[index].duration;
        let position = if limit.is_finite() && limit > 0.0 {
            position.min((limit - 0.05).max(0.0))
        } else {
            position
        };
        if self.paused_position.is_some() {
            self.paused_position = Some(position);
            return Ok(());
        }
        self.start(
            index,
            position,
            self.status_at(&snapshot) == PlaybackStatus::Paused,
        )
    }

    pub fn set_equalizer(&mut self, equalizer: Equalizer) -> Result<()> {
        let filter = equalizer.filter()?;
        let snapshot = self.snapshot();
        let state = self.status_at(&snapshot);
        if self.equalizer != equalizer
            && self.paused_position.is_none()
            && self.audition.is_none()
            && matches!(
                state,
                PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::Loading
            )
            && let Some(index) = self.index_at(&snapshot)
        {
            let position = self.position_at(&snapshot);
            self.play_from(
                self.playback_queue.clone(),
                index,
                position,
                filter,
                state == PlaybackStatus::Paused,
            )?;
            self.index = Some(index);
        }
        self.equalizer = equalizer;
        Ok(())
    }

    pub fn change_volume(&mut self, step: i16) {
        self.volume = (i16::from(self.volume) + step).clamp(0, 100) as u8;
        self.output.set_volume(self.volume);
    }

    pub fn hold_for_audition(&mut self) {
        let snapshot = self.snapshot();
        if self.paused_position.is_none()
            && let Some(index) = self.index_at(&snapshot)
        {
            self.index = Some(index);
            self.paused_position = Some(if self.status_at(&snapshot) == PlaybackStatus::Finished {
                0.0
            } else {
                self.position_at(&snapshot)
            });
        }
        self.stop_audition();
        self.output.stop();
    }

    pub fn play_excerpt(
        &mut self,
        kind: Audition,
        path: PathBuf,
        offset: f64,
        seconds: f64,
        staging: Option<tempfile::TempDir>,
    ) -> Result<()> {
        self.output.play_excerpt(path, offset, seconds, staging)?;
        self.audition = Some(kind);
        Ok(())
    }

    pub fn stop_audition(&mut self) {
        if self.audition.take().is_some() {
            self.output.stop();
        }
    }

    pub fn stop(&mut self) {
        self.output.stop();
        self.reset_queue_file_check();
        self.index = None;
        self.queue = Arc::default();
        self.playback_queue = Arc::default();
        self.paused_position = None;
        self.audition = None;
    }

    pub fn advance_finished(&mut self) -> Result<()> {
        let snapshot = self.snapshot();
        if self.audition.is_none() && self.output.failed_missing_file() {
            // The next file can disappear after navigation selected it but
            // before the decoder opens it. Keep following the same direction.
            let result = self.skip_available(self.skipping_backward);
            if !matches!(result, Ok(true)) {
                self.output.stop();
            }
            return result.map(|_| ());
        }
        if snapshot.track_index.is_none()
            && self.status_at(&snapshot) == PlaybackStatus::Finished
            && let Err(error) = self.skip(false)
        {
            self.output.stop();
            return Err(error);
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        self.reset_queue_file_check();
        self.output.shutdown().await;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PlayerFocus {
    #[default]
    Tracks,
    Playlists,
    Transport,
    Queue,
}

impl PlayerFocus {
    pub fn step(self, backward: bool, queue_expanded: bool) -> Self {
        use PlayerFocus::{Playlists, Queue, Tracks, Transport};
        match (self, backward) {
            (Transport, false) | (Tracks, true) if queue_expanded => Queue,
            (Tracks, false) | (Transport, true) => Playlists,
            (Playlists, false) | (Tracks, true) | (Queue, true) => Transport,
            (Transport, false) | (Playlists, true) | (Queue, false) => Tracks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn check_files(player: &mut Player) {
        player.checked_at = None;
        player.refresh_queue_files();
        tokio::time::timeout(Duration::from_secs(3), async {
            while player.file_check.is_some() {
                tokio::time::sleep(Duration::from_millis(2)).await;
                player.refresh_queue_files();
            }
        })
        .await
        .expect("finished checking queue files");
    }

    fn upcoming_ids(player: &Player) -> Vec<&str> {
        player
            .upcoming_at(&player.snapshot())
            .into_iter()
            .map(|track| track.id.as_str())
            .collect()
    }

    #[tokio::test]
    async fn queue_hides_removed_files_and_restores_their_original_positions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let tracks: Arc<[LibraryTrack]> = ["current", "zulu", "alpha", "bravo"]
            .into_iter()
            .map(|id| LibraryTrack {
                id: id.into(),
                path: directory.path().join(id).to_string_lossy().into_owned(),
                ..LibraryTrack::default()
            })
            .collect();
        for track in tracks.iter() {
            std::fs::write(&track.path, b"fixture")?;
        }
        let mut player = Player::new(
            directory
                .path()
                .join("unused-ffmpeg")
                .to_string_lossy()
                .into_owned(),
        );
        player.play_tracks(tracks.clone(), 0)?;
        assert_eq!(upcoming_ids(&player), ["zulu", "alpha", "bravo"]);

        std::fs::remove_file(&tracks[2].path)?;
        check_files(&mut player).await;
        assert_eq!(upcoming_ids(&player), ["zulu", "bravo"]);
        std::fs::write(&tracks[2].path, b"fixture")?;
        check_files(&mut player).await;
        assert_eq!(upcoming_ids(&player), ["zulu", "alpha", "bravo"]);

        // Skip must also handle deletions that happen between display refreshes.
        std::fs::remove_file(&tracks[1].path)?;
        player.skip(false)?;
        assert_eq!(player.track().unwrap().id, "alpha");
        player.skip(true)?;
        assert_eq!(player.track().unwrap().id, "current");
        player.shutdown().await;
        Ok(())
    }
}
