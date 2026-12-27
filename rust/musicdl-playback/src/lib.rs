//! Decode a selected library file to bounded PCM and play it on the system output device.

mod decode;
mod output;
mod sequence;
mod smart;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

use musicdl_core::{
    error::{Error, Result},
    safety::redact,
    settings::TrackTransition,
};
use tempfile::TempDir;
use tokio::{
    runtime::Handle,
    sync::{OnceCell, mpsc, watch},
    task::JoinHandle,
};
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
    pub track_index: Option<usize>,
}

pub fn track_file_missing(path: &Path) -> bool {
    decode::missing_file(&std::fs::metadata(path))
}

/// A queue and the furthest entry reached by any of its playback sessions.
#[derive(Default)]
pub struct PlaybackQueue {
    paths: Arc<[PathBuf]>,
    // Zero means no audio has been rendered. Otherwise this is the index plus one.
    rendered_through: AtomicUsize,
}

impl PlaybackQueue {
    pub fn new(paths: Arc<[PathBuf]>) -> Self {
        Self {
            paths,
            ..Self::default()
        }
    }

    pub fn rendered_through(self: &Arc<Self>) -> Option<QueuePosition> {
        let index = self
            .rendered_through
            .load(Ordering::Acquire)
            .checked_sub(1)?;
        Some(QueuePosition {
            queue: self.clone(),
            index,
        })
    }

    fn mark_rendered(&self, index: usize) {
        let through = index + 1;
        if through > self.rendered_through.load(Ordering::Relaxed) {
            self.rendered_through.fetch_max(through, Ordering::Release);
        }
    }
}

/// A queue entry that retains its identity when the decoder restarts.
#[derive(Clone)]
pub struct QueuePosition {
    queue: Arc<PlaybackQueue>,
    index: usize,
}

impl QueuePosition {
    pub fn is_at_or_before(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.queue, &other.queue) && self.index <= other.index
    }
}

/// Identifies a track in one playback session, including repeated queue entries.
#[derive(Clone)]
pub struct TrackCursor {
    session: Arc<Session>,
    index: Option<usize>,
}

impl PartialEq for TrackCursor {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && Arc::ptr_eq(&self.session, &other.session)
    }
}

impl Eq for TrackCursor {}

impl std::fmt::Debug for TrackCursor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("TrackCursor")
            .field(&self.index)
            .finish()
    }
}

impl TrackCursor {
    pub fn queue_position(&self) -> Option<QueuePosition> {
        let start = self.session.queue_start.as_ref()?;
        Some(QueuePosition {
            queue: start.queue.clone(),
            index: self.index.unwrap_or(start.index),
        })
    }

    pub fn is_playing(&self) -> bool {
        let session = &self.session;
        !session.stopped.load(Ordering::Acquire)
            && !session.paused.load(Ordering::Acquire)
            && session.ready.load(Ordering::Acquire)
            && !session.drained.load(Ordering::Acquire)
            && session.error.get().is_none()
            && session.track_index.load(Ordering::SeqCst) == self.index.unwrap_or(usize::MAX)
    }
}

pub struct TrackHandoff {
    pub cursor: TrackCursor,
    pub index: usize,
    pub position: f64,
    pub played_at: Instant,
}

#[derive(Clone, Default)]
struct PreparedTracks {
    indices: Vec<usize>,
    // Retain the end of the prepared range even when its last files were missing.
    considered_through: Option<usize>,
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
    queue_frames_played: AtomicU64,
    track_index: AtomicUsize,
    clock_sequence: AtomicUsize,
    prepared_tracks: Mutex<PreparedTracks>,
    initial_index: usize,
    queue_start: Option<QueuePosition>,
    error: OnceLock<Error>,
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
            queue_frames_played: AtomicU64::new(0),
            track_index: AtomicUsize::new(usize::MAX),
            clock_sequence: AtomicUsize::new(0),
            prepared_tracks: Mutex::default(),
            initial_index: usize::MAX,
            queue_start: None,
            error: OnceLock::new(),
        }
    }

    fn publish_position(&self, index: usize, frames: u64) {
        if let Some(start) = &self.queue_start {
            start.queue.mark_rendered(index);
        }
        // Only the device callback writes this pair. Readers retry if it changed.
        self.clock_sequence.fetch_add(1, Ordering::SeqCst);
        self.track_index.store(index, Ordering::SeqCst);
        self.frames_played.store(frames, Ordering::SeqCst);
        self.clock_sequence.fetch_add(1, Ordering::SeqCst);
    }

    fn position_frames(&self) -> (usize, u64) {
        loop {
            let before = self.clock_sequence.load(Ordering::SeqCst);
            let index = self.track_index.load(Ordering::SeqCst);
            let frames = self.frames_played.load(Ordering::SeqCst);
            if before.is_multiple_of(2) && before == self.clock_sequence.load(Ordering::SeqCst) {
                return (index, frames);
            }
        }
    }

    fn prepare_track(&self, index: usize) {
        let current = self.track_index.load(Ordering::Acquire);
        let mut prepared = self.prepared_tracks.lock().unwrap();
        if current != usize::MAX {
            prepared.indices.retain(|&entry| entry > current);
        }
        if prepared.indices.last() != Some(&index) {
            prepared.indices.push(index);
        }
        prepared.considered_through = Some(index);
    }

    fn discard_prepared_track(&self, index: usize) {
        self.prepared_tracks
            .lock()
            .unwrap()
            .indices
            .retain(|&entry| entry != index);
    }

    fn prepared_tracks_changed(&self) -> bool {
        let Some(start) = &self.queue_start else {
            return false;
        };
        let prepared = self.prepared_tracks.lock().unwrap().clone();
        let Some(last) = prepared.considered_through else {
            return false;
        };
        let (index, _) = self.position_frames();
        let current = if index == usize::MAX {
            start.index
        } else {
            index
        };
        let mut planned = prepared
            .indices
            .into_iter()
            .skip_while(|&entry| entry <= current)
            .peekable();
        (current + 1..=last).any(|entry| {
            let was_prepared = planned.next_if_eq(&entry).is_some();
            let available = !track_file_missing(&start.queue.paths[entry]);
            was_prepared != available
        })
    }

    fn snapshot(&self) -> PlaybackSnapshot {
        let error = self.error.get().map(|error| error.message.clone());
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
        let (index, frames) = self.position_frames();
        let start = if index == self.initial_index {
            self.start
        } else {
            0.0
        };
        let sample_rate = self.sample_rate.load(Ordering::Relaxed).max(1);
        PlaybackSnapshot {
            status,
            position: start + frames as f64 / f64::from(sample_rate),
            track_index: (index != usize::MAX).then_some(index),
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
    sequence: Option<sequence::Sequence>,
    seek_mode: decode::SeekMode,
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
    handoffs: Option<mpsc::UnboundedSender<TrackHandoff>>,
}

impl Playback {
    pub fn new(ffmpeg: String) -> Self {
        Self {
            ffmpeg,
            volume: Arc::new(AtomicU8::new(100)),
            current: None,
            worker: None,
            handoffs: None,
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
            sequence: None,
            seek_mode: decode::SeekMode::default(),
        };
        self.queue(request)
    }

    /// Play a queue entry and apply the selected transition on the output stream.
    pub fn play_queue(
        &mut self,
        queue: Arc<PlaybackQueue>,
        index: usize,
        start: f64,
        filter: Option<String>,
        paused: bool,
        (transition, fade_seconds): (TrackTransition, u8),
    ) -> Result<()> {
        let path = queue
            .paths
            .get(index)
            .ok_or_else(|| {
                Error::new(
                    "PLAYBACK_QUEUE",
                    "The selected track is missing from the queue.",
                )
            })?
            .clone();
        let mut session = Session::new(start, paused);
        let sequence = (transition != TrackTransition::Off).then(|| {
            session.initial_index = index;
            session.track_index.store(index, Ordering::Relaxed);
            sequence::Sequence {
                paths: queue.paths.clone(),
                index,
                fade_seconds: if transition.uses_crossfade() {
                    fade_seconds.min(12)
                } else {
                    0
                },
                smart: transition == TrackTransition::Smart,
                handoffs: self.handoffs.clone(),
            }
        });
        session.queue_start = Some(QueuePosition { queue, index });
        self.queue(Request {
            path,
            filter,
            duration: None,
            session: Arc::new(session),
            _temporary: None,
            sequence,
            seek_mode: decode::SeekMode::default(),
        })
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
            sequence: None,
            seek_mode: decode::SeekMode::default(),
        };
        self.queue(request)
    }

    fn queue(&mut self, request: Request) -> Result<()> {
        if let Some(current) = self.current.take() {
            current.stopped.store(true, Ordering::Release);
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
            let _ = session.error.set(error.clone());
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
            session.paused.store(paused, Ordering::Release);
        }
    }

    /// Check whether unplayed transitions still reflect the available files.
    pub fn resume_needs_rebuffer(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|session| session.prepared_tracks_changed())
    }

    pub fn set_volume(&mut self, volume: u8) {
        self.volume.store(volume.min(100), Ordering::Relaxed);
    }

    pub fn stop(&mut self) {
        if let Some(session) = self.current.take() {
            session.stopped.store(true, Ordering::Release);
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
                track_index: None,
            },
            |session| session.snapshot(),
        )
    }

    pub fn failed_missing_file(&self) -> bool {
        self.current
            .as_ref()
            .and_then(|session| session.error.get())
            .is_some_and(|error| error.code == "PLAYBACK_MISSING")
    }

    pub fn subscribe_handoffs(&mut self) -> mpsc::UnboundedReceiver<TrackHandoff> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.handoffs = Some(sender);
        receiver
    }

    pub fn cursor(&self, index: Option<usize>) -> Option<TrackCursor> {
        self.current.as_ref().map(|session| TrackCursor {
            session: session.clone(),
            index,
        })
    }

    pub fn owns_cursor(&self, cursor: &TrackCursor) -> bool {
        self.current
            .as_ref()
            .is_some_and(|session| Arc::ptr_eq(session, &cursor.session))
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
            session.stopped.store(true, Ordering::Release);
        }
    }
}

async fn run_worker(
    mut requests: watch::Receiver<PendingRequest>,
    ffmpeg: String,
    volume: Arc<AtomicU8>,
) {
    let seek_mode = OnceCell::new();
    while requests.changed().await.is_ok() {
        let request = requests.borrow_and_update().0.lock().unwrap().take();
        let Some(mut request) = request else { continue };
        let session = request.session.clone();
        let cancel = CancellationToken::new();
        let playback = run_request(&mut request, &ffmpeg, &seek_mode, volume.clone(), &cancel);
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
            let _ = session.error.set(error);
        }
    }
}

async fn run_request(
    request: &mut Request,
    ffmpeg: &str,
    seek_mode: &OnceCell<decode::SeekMode>,
    volume: Arc<AtomicU8>,
    cancel: &CancellationToken,
) -> Result<()> {
    let input = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        result = decode::local_input(&request.path) => result?,
    };
    if request.session.start > 0.0 {
        request.seek_mode = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            mode = seek_mode.get_or_init(|| decode::SeekMode::detect(ffmpeg)) => *mode,
        };
    }
    let session = request.session.clone();
    let queued = request.sequence.is_some();
    let output = tokio::task::spawn_blocking(move || output::open(session, volume, queued))
        .await
        .map_err(|_| Error::new("PLAYBACK_DEVICE", "Could not initialize audio output."))??;
    if cancel.is_cancelled() {
        return Ok(());
    }
    if let Some(sequence) = &request.sequence {
        sequence::play(ffmpeg, input, request, sequence, output, cancel).await
    } else {
        decode::play(ffmpeg, input, request, output, cancel).await
    }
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
    async fn seeking_keeps_the_private_queue_entry_across_decoder_sessions() -> Result<()> {
        // Repeated filenames are distinct queue entries. Simulate consumption
        // directly before yielding to the worker so no audio device is needed.
        let paths: Arc<[PathBuf]> =
            [PathBuf::from("fixture.wav"), PathBuf::from("fixture.wav")].into();
        for transition in [
            (TrackTransition::Gapless, 0),
            (TrackTransition::Crossfade, 5),
        ] {
            let queue = Arc::new(PlaybackQueue::new(paths.clone()));
            let mut playback = Playback::new("ffmpeg".into());
            playback.play_queue(queue.clone(), 0, 0.0, None, false, transition)?;
            assert!(queue.rendered_through().is_none());

            playback.current.as_ref().unwrap().publish_position(0, 100);
            let original = playback.cursor(Some(0)).unwrap();
            let cutoff = queue.rendered_through().unwrap();

            playback.play_queue(queue.clone(), 0, 0.5, None, false, transition)?;
            let sought = playback.cursor(Some(0)).unwrap();
            assert_ne!(original, sought);
            assert!(!original.is_playing());
            assert_eq!(playback.snapshot().status, PlaybackStatus::Loading);
            let entry = sought.queue_position().unwrap();
            assert!(entry.is_at_or_before(&cutoff));
            assert!(entry.is_at_or_before(&queue.rendered_through().unwrap()));

            playback.current.as_ref().unwrap().publish_position(1, 1);
            let next = playback.cursor(Some(1)).unwrap().queue_position().unwrap();
            assert!(!next.is_at_or_before(&cutoff));

            let new_queue = Arc::new(PlaybackQueue::new(paths.clone()));
            playback.play_queue(new_queue.clone(), 0, 0.0, None, false, transition)?;
            assert!(new_queue.rendered_through().is_none());
            let replayed = playback.cursor(Some(0)).unwrap().queue_position().unwrap();
            assert!(!replayed.is_at_or_before(&cutoff));
            playback.shutdown().await;
        }
        Ok(())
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
