use musicdl_core::{error::Result, types::LibraryTrack};
use musicdl_media::audio::Equalizer;
use musicdl_playback::{Playback, PlaybackSnapshot, PlaybackStatus};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Audition {
    Original,
    Tuned,
}

pub(crate) struct Player {
    output: Playback,
    queue: Arc<[LibraryTrack]>,
    index: Option<usize>,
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
            index: None,
            paused_position: None,
            audition: None,
            equalizer: Equalizer::default(),
            volume,
        }
    }

    pub fn track(&self) -> Option<&LibraryTrack> {
        self.index.and_then(|index| self.queue.get(index))
    }

    pub fn upcoming(&self) -> &[LibraryTrack] {
        self.index
            .and_then(|index| self.queue.get(index + 1..))
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.output.snapshot()
    }

    pub fn status(&self) -> PlaybackStatus {
        if self.paused_position.is_some() {
            PlaybackStatus::Paused
        } else if self.audition.is_some() {
            PlaybackStatus::Idle
        } else {
            self.snapshot().status
        }
    }

    pub fn position(&self) -> f64 {
        self.paused_position
            .unwrap_or_else(|| self.snapshot().position)
    }

    pub fn play_tracks(&mut self, tracks: Arc<[LibraryTrack]>, index: usize) -> Result<()> {
        let Some(track) = tracks.get(index) else {
            return Ok(());
        };
        self.output.play(
            PathBuf::from(&track.path),
            0.0,
            self.equalizer.filter()?,
            false,
        )?;
        self.queue = tracks;
        self.index = Some(index);
        self.paused_position = None;
        self.audition = None;
        Ok(())
    }

    fn start(&mut self, index: usize, offset: f64, paused: bool) -> Result<()> {
        let Some(track) = self.queue.get(index) else {
            return Ok(());
        };
        self.output.play(
            PathBuf::from(&track.path),
            offset,
            self.equalizer.filter()?,
            paused,
        )?;
        self.index = Some(index);
        self.paused_position = None;
        Ok(())
    }

    pub fn toggle(&mut self) -> Result<()> {
        let Some(index) = self.index else {
            return Ok(());
        };
        if let Some(position) = self.paused_position {
            return self.start(index, position, false);
        }
        match self.status() {
            PlaybackStatus::Playing | PlaybackStatus::Loading => self.output.set_paused(true),
            PlaybackStatus::Paused => self.output.set_paused(false),
            _ => return self.start(index, 0.0, false),
        }
        Ok(())
    }

    pub fn skip(&mut self, backward: bool) -> Result<()> {
        let Some(index) = self.index else {
            return Ok(());
        };
        let target = if backward {
            index.checked_sub(1)
        } else {
            index.checked_add(1).filter(|next| *next < self.queue.len())
        };
        if let Some(next) = target {
            self.start(next, 0.0, false)?;
        }
        Ok(())
    }

    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        let Some(index) = self.index else {
            return Ok(());
        };
        let position = (self.position() + seconds).max(0.0);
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
        self.start(index, position, self.status() == PlaybackStatus::Paused)
    }

    pub fn set_equalizer(&mut self, equalizer: Equalizer) -> Result<()> {
        let filter = equalizer.filter()?;
        let state = self.status();
        if self.equalizer != equalizer
            && self.paused_position.is_none()
            && self.audition.is_none()
            && matches!(
                state,
                PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::Loading
            )
            && let Some(track) = self.track()
        {
            let path = PathBuf::from(&track.path);
            let position = self.position();
            self.output
                .play(path, position, filter, state == PlaybackStatus::Paused)?;
        }
        self.equalizer = equalizer;
        Ok(())
    }

    pub fn change_volume(&mut self, step: i16) {
        self.volume = (i16::from(self.volume) + step).clamp(0, 100) as u8;
        self.output.set_volume(self.volume);
    }

    pub fn hold_for_audition(&mut self) {
        if self.paused_position.is_none() && self.track().is_some() {
            self.paused_position = Some(if self.status() == PlaybackStatus::Finished {
                0.0
            } else {
                self.position()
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
        self.index = None;
        self.queue = Arc::default();
        self.paused_position = None;
        self.audition = None;
    }

    pub fn advance_finished(&mut self) -> Result<()> {
        if self.status() == PlaybackStatus::Finished
            && let Err(error) = self.skip(false)
        {
            self.output.stop();
            return Err(error);
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) {
        self.output.shutdown().await;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PlayerFocus {
    #[default]
    Tracks,
    Playlists,
    Transport,
}

impl PlayerFocus {
    pub fn step(self, backward: bool) -> Self {
        use PlayerFocus::{Playlists, Tracks, Transport};
        match (self, backward) {
            (Tracks, false) | (Transport, true) => Playlists,
            (Playlists, false) | (Tracks, true) => Transport,
            (Transport, false) | (Playlists, true) => Tracks,
        }
    }
}
