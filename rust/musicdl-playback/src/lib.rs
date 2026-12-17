//! Decode a selected library file to bounded PCM and play it on the system output device.

mod decode;
mod output;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
};

use musicdl_core::{
    error::{Error, Result},
    safety::redact,
};
use tempfile::TempDir;
use tokio::{runtime::Handle, sync::watch, task::JoinHandle};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackStatus {
    Idle,
    Loading,
    Playing,
    Paused,
    Finished,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackSnapshot {
    pub status: PlaybackStatus,
    pub position: f64,
    pub error: Option<String>,
}

struct Session {
    start: f64,
    paused: AtomicBool,
    stopped: AtomicBool,
    ready: AtomicBool,
    decoded: AtomicBool,
    drained: AtomicBool,
    sample_rate: AtomicU32,
    frames_played: AtomicU64,
    error: OnceLock<String>,
}

impl Session {
    fn new(start: f64, paused: bool) -> Self {
        Self {
            start,
            paused: AtomicBool::new(paused),
            stopped: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            decoded: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            sample_rate: AtomicU32::new(0),
            frames_played: AtomicU64::new(0),
            error: OnceLock::new(),
        }
    }

    fn snapshot(&self) -> PlaybackSnapshot {
        let error = self.error.get().cloned();
        let status = if error.is_some() {
            PlaybackStatus::Failed
        } else if self.drained.load(Ordering::Acquire) {
            PlaybackStatus::Finished
        } else if self.paused.load(Ordering::Relaxed) {
            PlaybackStatus::Paused
        } else if !self.ready.load(Ordering::Acquire) {
            PlaybackStatus::Loading
        } else {
            PlaybackStatus::Playing
        };
        let frames = self.frames_played.load(Ordering::Acquire);
        let sample_rate = self.sample_rate.load(Ordering::Relaxed).max(1);
        PlaybackSnapshot {
            status,
            position: self.start + frames as f64 / f64::from(sample_rate),
            error,
        }
    }
}

struct Request {
    path: PathBuf,
    filter: Option<String>,
    duration: Option<f64>,
    session: Arc<Session>,
    // Keep the audition file alive until its decoder has closed it.
    _temporary: Option<TempDir>,
}

// One replaceable slot bounds pending work. The worker takes the request so its
// temporary file is released even if the terminal snapshot remains visible.
#[derive(Default)]
struct PendingRequest(Mutex<Option<Request>>);

struct Worker {
    requests: watch::Sender<PendingRequest>,
    task: JoinHandle<()>,
}

pub struct Playback {
    ffmpeg: String,
    volume: Arc<AtomicU8>,
    current: Option<Arc<Session>>,
    worker: Option<Worker>,
}

impl Playback {
    pub fn new(ffmpeg: String) -> Self {
        Self {
            ffmpeg,
            volume: Arc::new(AtomicU8::new(100)),
            current: None,
            worker: None,
        }
    }

    /// Start decoding a local file at `start` seconds from the Tokio runtime.
    /// The optional filter must come from MusicDL's validated audio settings.
    pub fn play(
        &mut self,
        path: PathBuf,
        start: f64,
        filter: Option<String>,
        paused: bool,
    ) -> Result<()> {
        let request = Request {
            path,
            filter,
            duration: None,
            session: Arc::new(Session::new(start, paused)),
            _temporary: None,
        };
        self.queue(request)
    }

    /// Play a local excerpt, retaining ownership of any temporary render.
    pub fn play_excerpt(
        &mut self,
        path: PathBuf,
        start: f64,
        duration: f64,
        temporary: Option<TempDir>,
    ) -> Result<()> {
        let request = Request {
            path,
            filter: None,
            duration: Some(duration),
            session: Arc::new(Session::new(start, false)),
            _temporary: temporary,
        };
        self.queue(request)
    }

    fn queue(&mut self, request: Request) -> Result<()> {
        if let Some(current) = self.current.take() {
            current.stopped.store(true, Ordering::Relaxed);
        }
        let start = request.session.start;
        let validation_error = if !start.is_finite() || start < 0.0 {
            Some("Playback position must be a finite, nonnegative number.")
        } else if request.duration.is_some_and(|n| !n.is_finite() || n <= 0.0) {
            Some("Playback excerpt duration must be a finite, positive number.")
        } else {
            None
        };

        let result = match validation_error {
            Some(message) => Err(Error::new("PLAYBACK_POSITION", message)),
            None => self.submit(request),
        };
        if let Err(error) = &result {
            self.stop();
            let session = Session::new(
                if start.is_finite() {
                    start.max(0.0)
                } else {
                    0.0
                },
                false,
            );
            let _ = session.error.set(error.message.clone());
            self.current = Some(Arc::new(session));
        }
        result
    }

    fn submit(&mut self, request: Request) -> Result<()> {
        if self
            .worker
            .as_ref()
            .is_none_or(|worker| worker.requests.is_closed())
        {
            let runtime = Handle::try_current().map_err(|_| {
                Error::new("PLAYBACK_RUNTIME", "Playback requires the MusicDL runtime.")
            })?;
            let (requests, receiver) = watch::channel(PendingRequest::default());
            let task = runtime.spawn(run_worker(
                receiver,
                self.ffmpeg.clone(),
                self.volume.clone(),
            ));
            self.worker = Some(Worker { requests, task });
        }
        self.current = Some(request.session.clone());
        if let Some(worker) = &self.worker {
            worker
                .requests
                .send_replace(PendingRequest(Mutex::new(Some(request))));
        }
        Ok(())
    }

    pub fn set_paused(&mut self, paused: bool) {
        if let Some(session) = &self.current {
            session.paused.store(paused, Ordering::Relaxed);
        }
    }

    pub fn set_volume(&mut self, volume: u8) {
        self.volume.store(volume.min(100), Ordering::Relaxed);
    }

    pub fn stop(&mut self) {
        if let Some(session) = self.current.take() {
            session.stopped.store(true, Ordering::Relaxed);
        }
        if let Some(worker) = &self.worker {
            worker.requests.send_replace(PendingRequest::default());
        }
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.current.as_ref().map_or(
            PlaybackSnapshot {
                status: PlaybackStatus::Idle,
                position: 0.0,
                error: None,
            },
            |session| session.snapshot(),
        )
    }

    /// Stop playback and wait for any decoder process to be reaped.
    pub async fn shutdown(&mut self) {
        self.stop();
        if let Some(Worker { requests, task }) = self.worker.take() {
            drop(requests);
            let _ = task.await;
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        if let Some(session) = &self.current {
            session.stopped.store(true, Ordering::Relaxed);
        }
    }
}

async fn run_worker(
    mut requests: watch::Receiver<PendingRequest>,
    ffmpeg: String,
    volume: Arc<AtomicU8>,
) {
    while requests.changed().await.is_ok() {
        let request = requests.borrow_and_update().0.lock().unwrap().take();
        let Some(request) = request else { continue };
        let cancel = CancellationToken::new();
        let playback = run_request(&request, &ffmpeg, volume.clone(), &cancel);
        tokio::pin!(playback);
        // Wait for teardown before starting another device stream or decoder.
        let result = tokio::select! {
            biased;
            changed = requests.changed() => {
                cancel.cancel();
                let _ = playback.await;
                if changed.is_err() {
                    return;
                }
                requests.mark_changed();
                continue;
            }
            result = &mut playback => result,
        };
        if let Err(error) = result {
            let _ = request.session.error.set(error.message);
        }
    }
}

async fn run_request(
    request: &Request,
    ffmpeg: &str,
    volume: Arc<AtomicU8>,
    cancel: &CancellationToken,
) -> Result<()> {
    let input = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        result = decode::local_input(&request.path) => result?,
    };
    let session = request.session.clone();
    let output = tokio::task::spawn_blocking(move || output::open(session, volume))
        .await
        .map_err(|_| Error::new("PLAYBACK_DEVICE", "Could not initialize audio output."))??;
    if cancel.is_cancelled() {
        return Ok(());
    }
    decode::play(ffmpeg, input, request, output, cancel).await
}

fn diagnostic(message: &str) -> String {
    redact(message)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(600)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn new_and_controls_are_idle_without_a_runtime() {
        let mut playback = Playback::new("ffmpeg".into());
        playback.set_volume(50);
        playback.set_paused(true);
        playback.stop();
        assert_eq!(playback.snapshot().status, PlaybackStatus::Idle);
        assert!(playback.worker.is_none());
    }

    #[tokio::test]
    async fn only_the_latest_request_updates_the_snapshot() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut playback = Playback::new("ffmpeg".into());
        for start in 0..10 {
            playback.play(
                directory.path().join("missing.wav"),
                f64::from(start),
                None,
                false,
            )?;
            tokio::task::yield_now().await;
        }
        let temporary = tempfile::tempdir()?;
        let path = temporary.path().to_owned();
        playback.play_excerpt(path.join("missing.wav"), 10.25, 0.25, Some(temporary))?;
        let latest = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = playback.snapshot();
                if snapshot.status == PlaybackStatus::Failed && !path.exists() {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("Playback failure timed out");
        assert_eq!(latest.position, 10.25);
        assert!(
            latest
                .error
                .is_some_and(|error| error.starts_with("Could not open the selected audio file."))
        );
        playback.shutdown().await;
        assert_eq!(playback.snapshot().status, PlaybackStatus::Idle);
        Ok(())
    }
}
