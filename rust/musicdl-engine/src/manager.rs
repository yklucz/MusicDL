use crate::{
    collections::output_path,
    enrollment::{self, EnrollmentOptions, find_active_job},
    manifest,
    playlist_publication::PlaylistPublisher,
    source::{DownloadPipeline, ProgressHandler},
};
use futures_util::{FutureExt, StreamExt, stream};
use musicdl_core::{
    error::{Error, Result},
    lock::WorkerLock,
    safety::{ensure_safe_parent, hash_file, redact},
    settings::Settings,
    store::{JobPatch, Patch, Store, StoreTransaction, now_ms},
    types::{
        AudioInfo, AudioTuning, Collection, Job, JobDownloadOptions, LibraryTrack, Progress,
        Selection, Track,
    },
};
use musicdl_library::{check_cancel, copy_exclusive, mtime_ms, path_text, publish_staged, trim_js};
use musicdl_media::audio::{AudioInfo as MediaAudioInfo, ProcessedAudio};
use std::{
    collections::HashMap,
    fs::{self, Metadata},
    io::ErrorKind,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use crate::enrollment::EnqueueResult;

fn pending(status: &str) -> bool {
    matches!(status, "queued" | "retrying" | "downloading" | "processing")
}

fn active_attempt(status: &str) -> bool {
    matches!(status, "downloading" | "processing")
}

fn publication_started(job: &Job) -> bool {
    active_attempt(&job.status) && job.output_path.is_some() && job.file_hash.is_some()
}

fn current_attempt(tx: &StoreTransaction<'_>, id: &str, attempts: u32) -> Result<Option<Job>> {
    Ok(tx
        .job(id)?
        .filter(|job| active_attempt(&job.status) && job.attempts == attempts))
}

pub fn same_recording(a: &Track, b: &Track) -> bool {
    a.key == b.key
        || a.isrc
            .as_deref()
            .map(trim_js)
            .filter(|isrc| !isrc.is_empty())
            .is_some_and(|isrc| {
                b.isrc
                    .as_deref()
                    .is_some_and(|other| isrc.to_uppercase() == trim_js(other).to_uppercase())
            })
}

pub(crate) fn compatible_audio(
    track: &LibraryTrack,
    request: &Track,
    format: &str,
    has_original_output: impl FnOnce(&str) -> Result<bool>,
) -> Result<bool> {
    if request.is_spotify_text_entry() && track.album != request.album.as_deref().unwrap_or("") {
        return Ok(false);
    }
    compatible_format(track, format, has_original_output)
}

pub(crate) fn effective_tuning(options: Option<&JobDownloadOptions>) -> AudioTuning {
    options
        .and_then(|options| options.tuning.clone())
        .unwrap_or_default()
}

pub(crate) fn compatible_saved_tuning(
    requested: &AudioTuning,
    completed: Option<&Job>,
    verify_hash: impl FnOnce(&str) -> Result<bool>,
) -> Result<bool> {
    // A recording without a saved tuning receipt has unknown settings, even for Auto.
    let Some((tuning, hash)) = completed.and_then(|job| {
        job.download_options
            .as_ref()?
            .tuning
            .as_ref()
            .zip(job.file_hash.as_deref())
    }) else {
        return Ok(false);
    };
    Ok(tuning.matches_encoding(requested) && verify_hash(hash)?)
}

pub(crate) fn compatible_format(
    track: &LibraryTrack,
    format: &str,
    has_original_output: impl FnOnce(&str) -> Result<bool>,
) -> Result<bool> {
    let extension = Path::new(&track.path)
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let matches = if format == "m4a" {
        extension == "m4a" && matches!(track.codec.as_str(), "aac" | "alac")
    } else {
        format != "original" && extension == format && track.codec == format
    };
    Ok(matches || format == "original" && has_original_output(&track.path)?)
}

pub(crate) fn indexed_file_is_current(track: &LibraryTrack) -> Result<bool> {
    match fs::symlink_metadata(&track.path) {
        Ok(metadata) => index_matches_file(track, &metadata),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn index_matches_file(track: &LibraryTrack, metadata: &Metadata) -> Result<bool> {
    Ok(metadata.is_file() && metadata.len() == track.size && mtime_ms(metadata)? == track.mtime)
}

struct Active {
    cancel: CancellationToken,
    done: watch::Receiver<bool>,
    track: Track,
    format: String,
}

pub struct DownloadManager {
    pub store: Store,
    config: Arc<RwLock<Settings>>,
    pipeline: Arc<dyn DownloadPipeline>,
    state_dir: PathBuf,
    lock: Mutex<WorkerLock>,
    active: Mutex<HashMap<String, Active>>,
    running: AtomicBool,
    stopping: AtomicBool,
    worker_cancel: Mutex<CancellationToken>,
    worker: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    lifecycle: tokio::sync::Mutex<()>,
    playlists: PlaylistPublisher,
    changes: watch::Sender<u64>,
    wake: Notify,
    last_error: Mutex<Option<Error>>,
}

impl DownloadManager {
    pub fn new(
        store: Store,
        config: Arc<RwLock<Settings>>,
        pipeline: Arc<dyn DownloadPipeline>,
        state_dir: PathBuf,
    ) -> Arc<Self> {
        let (changes, _) = watch::channel(0);
        Arc::new(Self {
            lock: Mutex::new(WorkerLock::new(state_dir.join("worker.lock"))),
            store,
            config,
            pipeline,
            state_dir,
            active: Mutex::new(HashMap::new()),
            running: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            worker_cancel: Mutex::new(CancellationToken::new()),
            worker: tokio::sync::Mutex::new(None),
            lifecycle: tokio::sync::Mutex::new(()),
            playlists: PlaylistPublisher::default(),
            changes,
            wake: Notify::new(),
            last_error: Mutex::new(None),
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
    pub fn last_error(&self) -> Option<Error> {
        self.last_error.lock().ok().and_then(|value| value.clone())
    }
    fn report_worker_error(&self, error: Error) {
        if let Ok(mut slot) = self.last_error.lock() {
            *slot = Some(error);
        }
        self.changed();
    }
    fn settings(&self) -> Result<Settings> {
        self.config
            .read()
            .map(|value| value.clone())
            .map_err(|_| Error::new("CONFIG", "Settings lock failed."))
    }
    fn changed(&self) {
        self.changes
            .send_modify(|value| *value = value.wrapping_add(1));
        self.wake.notify_one();
    }

    pub async fn enqueue(
        self: &Arc<Self>,
        tracks: &[Track],
        format: &str,
        batch_id: Option<String>,
        collection: Option<&Collection>,
    ) -> Result<EnqueueResult> {
        let mut results = self
            .enroll(
                vec![Selection {
                    tracks: tracks.to_vec(),
                    collection: collection.cloned(),
                }],
                self.settings()?,
                EnrollmentOptions {
                    format: format.into(),
                    batch_id,
                    playlist: None,
                    download: None,
                },
                CancellationToken::new(),
            )
            .await?;
        Ok(results.pop().unwrap_or_default())
    }

    pub(crate) async fn enroll(
        &self,
        groups: Vec<Selection>,
        settings: Settings,
        options: EnrollmentOptions,
        cancel: CancellationToken,
    ) -> Result<Vec<EnqueueResult>> {
        let store = self.store.clone();
        let cancel = cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let (groups, settings, options, paths) = tokio::task::spawn_blocking({
            let store = store.clone();
            let cancel = cancel.clone();
            move || -> Result<_> {
                let paths = if groups
                    .iter()
                    .flat_map(|group| &group.tracks)
                    .any(Track::is_spotify_text_entry)
                {
                    enrollment::album_candidates(&store, &groups, &settings, &options, &cancel)?
                } else {
                    Default::default()
                };
                Ok((groups, settings, options, paths))
            }
        })
        .await
        .map_err(|error| Error::new("QUEUE", error.to_string()))??;
        // Probes may be slow on external drives. Keep them outside the SQLite write lock.
        let verified_albums: HashMap<_, _> = stream::iter(paths)
            .map(|path| async {
                let verified = self.verify_album(&path, cancel.clone()).await.ok()?;
                Some((path, verified))
            })
            .buffer_unordered(4)
            .filter_map(std::future::ready)
            .collect()
            .await;
        let results = tokio::task::spawn_blocking(move || {
            enrollment::commit(
                &store,
                &groups,
                &settings,
                &options,
                &cancel,
                &verified_albums,
            )
        })
        .await
        .map_err(|error| Error::new("QUEUE", error.to_string()))??;
        self.changed();
        for result in &results {
            if let Some(destination) = &result.destination {
                self.sync_skip_report(destination, result.added.first(), None)
                    .await;
                if !result.skipped.is_empty() {
                    let _ = manifest::sync(&self.store, destination).await;
                }
            }
        }
        Ok(results)
    }

    async fn verify_album(
        &self,
        path: &Path,
        cancel: CancellationToken,
    ) -> Result<enrollment::VerifiedAlbum> {
        check_cancel(&cancel)?;
        if !tokio::fs::symlink_metadata(path).await?.is_file() {
            return Err(Error::new(
                "UNSAFE_PATH",
                "The existing audio must be a regular file.",
            ));
        }
        let hash = hash_path(path).await?;
        let info = self.pipeline.probe_audio(path, cancel.clone()).await?;
        check_cancel(&cancel)?;
        if hash_path(path).await? != hash {
            return Err(Error::new(
                "FILE_CHANGED",
                "The audio changed during metadata verification.",
            ));
        }
        Ok(enrollment::VerifiedAlbum {
            hash,
            album: info.tags.get("album").cloned(),
        })
    }

    pub async fn start(self: &Arc<Self>) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        if self.is_running() {
            return Ok(());
        }
        if self.worker.lock().await.is_some() {
            return Err(self.last_error().unwrap_or_else(|| {
                Error::new(
                    "QUEUE_STOPPED",
                    "Stop the previous queue worker before restarting.",
                )
            }));
        }
        self.lock
            .lock()
            .map_err(|_| Error::new("LOCKED", "Worker lock failed."))?
            .acquire()?;
        self.stopping.store(false, Ordering::Release);
        let result = async {
            tokio::fs::create_dir_all(self.state_dir.join("staging")).await?;
            for job in self.store.interrupted_jobs()? {
                if let Some(metadata) = verified_publication(&job).await? {
                    let info = job.audio_info.clone().unwrap_or_else(|| AudioInfo {
                        duration: job.track.duration.unwrap_or(0.0),
                        codec: job.format.clone(),
                        bitrate: job
                            .track
                            .source
                            .as_ref()
                            .and_then(|source| source.bitrate)
                            .unwrap_or(0.0),
                        ..AudioInfo::default()
                    });
                    self.complete(&job, &info, &metadata)?;
                    self.sync_manifest(&job).await;
                    self.cleanup_completed(&job).await;
                } else {
                    self.store.transaction(|tx| {
                        if current_attempt(tx, &job.id, job.attempts)?.is_some() {
                            tx.update_job(
                                &job.id,
                                &JobPatch {
                                    status: Patch::Value("queued".into()),
                                    progress: Patch::Null,
                                    error: Patch::Value("Recovered after interruption.".into()),
                                    next_attempt_at: Patch::Value(0),
                                    output_path: Patch::Null,
                                    file_hash: Patch::Null,
                                    audio_info: Patch::Null,
                                    ..JobPatch::default()
                                },
                            )?;
                        }
                        Ok(())
                    })?;
                }
            }
            for (destination, pending) in self.store.collection_manifest_candidates()? {
                if let Err(error) = manifest::recover(&self.store, &destination, pending).await {
                    eprintln!(
                        "MusicDL could not recover the playlist manifest. {}",
                        redact(&error.message)
                    );
                }
            }
            for destination in self.store.pending_skip_reports()? {
                self.sync_skip_report(&destination, None, None).await;
            }
            self.sync_playlists().await
        }
        .await;
        if let Err(error) = result {
            self.lock
                .lock()
                .map_err(|_| Error::new("LOCKED", "Worker lock failed."))?
                .release()?;
            return Err(error);
        }
        let cancel = CancellationToken::new();
        *self
            .worker_cancel
            .lock()
            .map_err(|_| Error::new("QUEUE_STOPPED", "Worker cancellation lock failed."))? =
            cancel.clone();
        self.running.store(true, Ordering::Release);
        *self
            .last_error
            .lock()
            .map_err(|_| Error::new("QUEUE_STOPPED", "Worker error lock failed."))? = None;
        let weak = Arc::downgrade(self);
        let worker = tokio::spawn(async move {
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(manager) = weak.upgrade() else {
                    break;
                };
                if let Err(error) = manager.tick() {
                    manager.running.store(false, Ordering::Release);
                    manager.report_worker_error(error);
                    break;
                }
                tokio::select! { _ = cancel.cancelled() => break, _ = manager.wake.notified() => {}, _ = tokio::time::sleep(Duration::from_millis(50)) => {} }
            }
        });
        *self.worker.lock().await = Some(worker);
        self.changed();
        Ok(())
    }

    pub async fn stop(&self) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.stopping.store(true, Ordering::Release);
        self.running.store(false, Ordering::Release);
        self.worker_cancel
            .lock()
            .map_err(|_| Error::new("QUEUE_STOPPED", "Worker cancellation lock failed."))?
            .cancel();
        if let Some(worker) = self.worker.lock().await.take() {
            let _ = worker.await;
        }
        let receivers = {
            let active = self
                .active
                .lock()
                .map_err(|_| Error::new("QUEUE_STOPPED", "Active jobs lock failed."))?;
            active
                .values()
                .map(|active| {
                    active.cancel.cancel();
                    active.done.clone()
                })
                .collect::<Vec<_>>()
        };
        for mut done in receivers {
            let _ = done.wait_for(|complete| *complete).await;
        }
        self.lock
            .lock()
            .map_err(|_| Error::new("LOCKED", "Worker lock failed."))?
            .release()?;
        self.stopping.store(false, Ordering::Release);
        self.changed();
        Ok(())
    }

    pub async fn drain(&self, cancel: CancellationToken) -> Result<()> {
        loop {
            check_cancel(&cancel)?;
            if let Some(error) = self.last_error() {
                return Err(error);
            }
            let active = !self
                .active
                .lock()
                .map_err(|_| Error::new("QUEUE_STOPPED", "Active jobs lock failed."))?
                .is_empty();
            if !active && !self.store.has_pending_jobs()? {
                break;
            }
            if !self.is_running() {
                return Err(self.last_error().unwrap_or_else(|| {
                    Error::new("QUEUE_STOPPED", "Queue worker is not running.")
                }));
            }
            tokio::select! { _ = cancel.cancelled() => return Err(Error::cancelled()), _ = tokio::time::sleep(Duration::from_millis(25)) => {} }
        }
        self.sync_playlists().await
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let (active, cleanup, cancelled_job) = {
            // Match tick's lock order, so a queued cancellation cannot race a claim.
            let active = self
                .active
                .lock()
                .map_err(|_| Error::new("QUEUE_STOPPED", "Active jobs lock failed."))?;
            self.store.transaction(|tx| {
                let Some(job) = tx.job(id)?.filter(|job| pending(&job.status)) else {
                    return Ok((None, false, None));
                };
                if publication_started(&job) {
                    return Err(Error::new(
                        "PUBLISHING",
                        "The file is being finalized and can no longer be cancelled.",
                    ));
                }
                let task = active
                    .get(id)
                    .map(|task| (task.cancel.clone(), task.done.clone()));
                tx.update_job(
                    id,
                    &JobPatch {
                        status: Patch::Value("cancelled".into()),
                        error: Patch::Value("Cancelled by user.".into()),
                        progress: Patch::Null,
                        ..JobPatch::default()
                    },
                )?;
                if let Some(destination) = &job.destination {
                    tx.mark_skip_report_pending(destination, &job.id)?;
                }
                tx.add_history(&job, "cancelled", "")?;
                let cleanup = task.is_none() && !active_attempt(&job.status);
                Ok((task, cleanup, Some(job)))
            })?
        };
        if let Some((cancel, mut done)) = active {
            cancel.cancel();
            let _ = done.wait_for(|complete| *complete).await;
        } else if cleanup {
            let directory = self.staging_directory(id)?;
            let store = self.store.clone();
            let id = id.to_owned();
            tokio::task::spawn_blocking(move || {
                store.transaction(|tx| {
                    if tx.job(&id)?.is_some_and(|job| job.status == "cancelled") {
                        remove_staging(fs::remove_dir_all(directory))?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|error| Error::new("IO", error.to_string()))??;
        }
        if let Some(job) = &cancelled_job
            && let Some(destination) = &job.destination
        {
            self.sync_skip_report(destination, Some(job), Some(id))
                .await;
        }
        self.changed();
        Ok(())
    }

    pub fn retry(&self, id: &str) -> Result<()> {
        self.store.transaction(|tx| {
            let job = tx
                .job(id)?
                .filter(|job| matches!(job.status.as_str(), "failed" | "cancelled"))
                .ok_or_else(|| {
                    Error::new("SELECTION", "Only failed or cancelled jobs can be retried.")
                })?;
            let options = job.download_options.as_ref();
            if find_active_job(
                tx,
                &job.track,
                &job.format,
                job.destination.as_ref(),
                options.and_then(|options| options.output_root.as_deref()),
                options.and_then(|options| options.output_reservation.as_ref()),
            )?
            .is_some()
            {
                return Err(Error::new("DUPLICATE", "This output is already queued."));
            }
            if let Some(destination) = &job.destination {
                tx.mark_skip_report_pending(destination, &job.id)?;
            }
            tx.update_job(
                id,
                &JobPatch {
                    status: Patch::Value("queued".into()),
                    attempts: Patch::Value(0),
                    next_attempt_at: Patch::Value(0),
                    error: Patch::Null,
                    progress: Patch::Null,
                    output_path: Patch::Null,
                    file_hash: Patch::Null,
                    audio_info: Patch::Null,
                    ..JobPatch::default()
                },
            )
        })?;
        self.changed();
        Ok(())
    }

    fn tick(self: &Arc<Self>) -> Result<()> {
        if !self.is_running() || self.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(error) = self.last_error() {
            return Err(error);
        }
        let config = self.settings()?;
        let active = self
            .active
            .lock()
            .map_err(|_| Error::new("QUEUE_STOPPED", "Active jobs lock failed."))?;
        for (id, task) in active.iter() {
            if !self.store.job_has_active_attempt(id)? {
                task.cancel.cancel();
            }
        }
        if active.len() >= config.concurrency as usize {
            return Ok(());
        }
        drop(active);
        for id in self.store.ready_job_ids(now_ms())? {
            let mut active = self
                .active
                .lock()
                .map_err(|_| Error::new("QUEUE_STOPPED", "Active jobs lock failed."))?;
            if active.len() >= config.concurrency as usize {
                break;
            }
            let Some(mut job) = self.claim_queued_job(&id, &active)? else {
                continue;
            };
            let cancel = CancellationToken::new();
            let (done, receiver) = watch::channel(false);
            active.insert(
                job.id.clone(),
                Active {
                    cancel: cancel.clone(),
                    done: receiver,
                    track: job.track.clone(),
                    format: job.format.clone(),
                },
            );
            drop(active);
            let manager = self.clone();
            tokio::spawn(async move {
                let id = job.id.clone();
                if AssertUnwindSafe(manager.execute(&mut job, cancel.clone()))
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    let error = Error::new("WORKER", "The download worker failed unexpectedly.");
                    match manager.store.job(&id) {
                        Ok(Some(current)) if publication_started(&current) => {
                            manager.publication_failed(&current, &error);
                        }
                        Ok(_) => {
                            if manager.finish_failed_attempt(&job, &cancel, &error).await {
                                manager.sync_manifest(&job).await;
                            }
                        }
                        Err(error) => manager.report_worker_error(error),
                    }
                }
                if let Ok(mut active) = manager.active.lock() {
                    active.remove(&id);
                }
                let _ = done.send(true);
                manager.changed();
            });
            self.changed();
        }
        Ok(())
    }

    fn claim_queued_job(&self, id: &str, active: &HashMap<String, Active>) -> Result<Option<Job>> {
        self.store.transaction(|tx| {
            // The candidate list is only a hint. Cancellation, retry or metadata updates
            // may have changed the persisted job since that list was read.
            let Some(mut job) = tx.job(id)?.filter(|job| {
                matches!(job.status.as_str(), "queued" | "retrying")
                    && job.next_attempt_at <= now_ms()
            }) else {
                return Ok(None);
            };
            if active.contains_key(id)
                || (job.track.provider == "spotify"
                    && active
                        .values()
                        .filter(|task| task.track.provider == "spotify")
                        .count()
                        >= 3)
                || active.values().any(|task| {
                    task.format == job.format && same_recording(&task.track, &job.track)
                })
            {
                return Ok(None);
            }
            job.attempts = job.attempts.saturating_add(1);
            job.output_path = None;
            job.file_hash = None;
            tx.update_job(
                id,
                &JobPatch {
                    status: Patch::Value("downloading".into()),
                    attempts: Patch::Value(job.attempts),
                    error: Patch::Null,
                    output_path: Patch::Null,
                    file_hash: Patch::Null,
                    audio_info: Patch::Null,
                    ..JobPatch::default()
                },
            )?;
            Ok(Some(job))
        })
    }

    async fn execute(self: &Arc<Self>, job: &mut Job, cancel: CancellationToken) {
        let result = self.process_job(job, cancel.clone()).await;
        let should_sync = match result {
            Ok(()) => true,
            Err(error) => self.finish_failed_attempt(job, &cancel, &error).await,
        };
        if should_sync {
            self.sync_manifest(job).await;
            if let Err(error) = self.sync_playlists().await {
                let _ = self
                    .store
                    .add_history(job, "playlist-warning", &redact(&error.message));
            }
        }
        self.changed();
    }

    async fn finish_failed_attempt(
        &self,
        job: &Job,
        cancel: &CancellationToken,
        error: &Error,
    ) -> bool {
        if job.output_path.is_some() && job.file_hash.is_some() {
            self.publication_failed(job, error);
            return false;
        }

        let config = self.settings().ok();
        let stopped = cancel.is_cancelled() && self.stopping.load(Ordering::Acquire);
        let cancelled = (cancel.is_cancelled() || error.is_cancelled()) && !stopped;
        let retryable = !cancelled
            && !stopped
            && error.retryable
            && config
                .as_ref()
                .is_some_and(|config| job.attempts <= config.max_retries);
        let (status, message) = if stopped {
            ("queued", "Application closed; queued for recovery.".into())
        } else if cancelled {
            ("cancelled", "Cancelled by user.".into())
        } else {
            let status = if retryable {
                "retrying"
            } else if error.code == "NO_MATCH" {
                "skipped"
            } else {
                "failed"
            };
            (status, redact(&error.message))
        };
        let next = if retryable {
            let base = config
                .as_ref()
                .map_or(1000, |config| u64::from(config.retry_base_ms));
            let scale = 1_u64
                .checked_shl(job.attempts.saturating_sub(1))
                .unwrap_or(u64::MAX);
            now_ms().saturating_add(base.saturating_mul(scale).min(60_000) as i64)
        } else {
            0
        };
        let result = self.store.transaction(|tx| {
            if current_attempt(tx, &job.id, job.attempts)?.is_none() {
                return Ok(false);
            }
            tx.update_job(
                &job.id,
                &JobPatch {
                    status: Patch::Value(status.into()),
                    error: Patch::Value(message.clone()),
                    next_attempt_at: Patch::Value(next),
                    progress: Patch::Null,
                    output_path: Patch::Null,
                    file_hash: Patch::Null,
                    audio_info: Patch::Null,
                    track: if status == "skipped" {
                        Patch::Value(job.track.clone())
                    } else {
                        Patch::Unchanged
                    },
                    ..JobPatch::default()
                },
            )?;
            if !pending(status)
                && let Some(destination) = &job.destination
            {
                tx.mark_skip_report_pending(destination, &job.id)?;
                if status == "skipped" {
                    manifest::mark_pending(tx, destination)?;
                }
            }
            tx.add_history(job, status, &message)?;
            Ok(true)
        });
        match result {
            Ok(applied) => {
                if !applied || !pending(status) {
                    let _ = self.cleanup(&job.id).await;
                }
                applied && !pending(status)
            }
            Err(error) => {
                self.report_worker_error(error);
                false
            }
        }
    }

    fn publication_failed(&self, job: &Job, error: &Error) {
        let message = format!(
            "The output may already be saved. Restart the download queue to recover it. {}",
            redact(&error.message),
        );
        let _ = self.store.add_history(job, "publication-warning", &message);
        self.report_worker_error(Error::new("RECOVERY", message));
    }

    fn update_unpublished_attempt(
        &self,
        id: &str,
        attempts: u32,
        cancel: &CancellationToken,
        patch: &JobPatch,
    ) -> Result<()> {
        self.store.transaction(|tx| {
            check_cancel(cancel)?;
            let Some(job) = current_attempt(tx, id, attempts)? else {
                return Err(Error::cancelled());
            };
            if publication_started(&job) {
                return Err(Error::new(
                    "PUBLISHING",
                    "The file is already being finalized.",
                ));
            }
            tx.update_job(id, patch)
        })
    }

    async fn process_job(self: &Arc<Self>, job: &mut Job, cancel: CancellationToken) -> Result<()> {
        let config = self.settings()?;
        check_cancel(&cancel)?;
        let staging = self.staging_directory(&job.id)?;
        tokio::fs::create_dir_all(&staging).await?;
        let audio = if let Some(audio) = self.reuse_audio(job, &staging, cancel.clone()).await? {
            audio
        } else {
            let manager = self.clone();
            let id = job.id.clone();
            let attempts = job.attempts;
            let operation = cancel.clone();
            let update: ProgressHandler = Arc::new(move |progress, track| {
                let result = manager.update_unpublished_attempt(
                    &id,
                    attempts,
                    &operation,
                    &JobPatch {
                        status: if progress.stage == "processing" {
                            Patch::Value("processing".into())
                        } else {
                            Patch::Unchanged
                        },
                        progress: Patch::Value(progress),
                        track: Patch::Value(track.clone()),
                        ..JobPatch::default()
                    },
                );
                if result.as_ref().is_err_and(|error| error.is_cancelled()) {
                    operation.cancel();
                }
                result?;
                manager.changed();
                Ok(())
            });
            let result = self
                .pipeline
                .run(job, &staging, cancel.clone(), update)
                .await?;
            job.track = result.track;
            result.audio
        };
        check_cancel(&cancel)?;
        let options = job.download_options.as_ref();
        let (root, output) = if let Some(reservation) =
            options.and_then(|options| options.output_reservation.as_ref())
        {
            let mut path = PathBuf::from(&reservation.path);
            if job.format == "original" {
                if audio.extension.is_empty()
                    || audio.extension.len() > 8
                    || !audio
                        .extension
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric())
                {
                    return Err(Error::new("FORMAT", "Invalid output extension."));
                }
                path.set_extension(&audio.extension);
            }
            (Path::new(&reservation.root), path)
        } else {
            output_path(
                &config,
                &job.track,
                job.destination.as_ref(),
                options.and_then(|options| options.output_root.as_deref()),
                &audio.extension,
            )?
        };
        ensure_safe_parent(root, &output)?;
        if tokio::fs::try_exists(&output).await? {
            return Err(Error::new(
                "EXISTS",
                format!(
                    "File already exists: {}. Change the filename template or import the existing file.",
                    output.file_name().unwrap_or_default().to_string_lossy()
                ),
            ));
        }
        if job.track.is_spotify_text_entry()
            && audio.info.tags.get("album") != job.track.album.as_ref()
        {
            return Err(Error::new(
                "METADATA",
                "The processed audio has a different album tag from the track list.",
            ));
        }
        let hash = hash_path(&audio.file).await?;
        let info = AudioInfo {
            codec: audio.info.codec,
            duration: audio.info.duration,
            bitrate: audio.info.bitrate,
            ..AudioInfo::default()
        };
        // The reservation and cancel share a write transaction. After reservation,
        // finish publication or leave the path and hash for startup recovery.
        self.update_unpublished_attempt(
            &job.id,
            job.attempts,
            &cancel,
            &JobPatch {
                status: Patch::Value("processing".into()),
                track: Patch::Value(job.track.clone()),
                output_path: Patch::Value(path_text(&output)),
                file_hash: Patch::Value(hash.clone()),
                audio_info: Patch::Value(info.clone()),
                ..JobPatch::default()
            },
        )?;
        if let Err(error) = publish_staged(&audio.file, &output).await {
            if error.code == "EEXIST" {
                return Err(Error::new(
                    "EXISTS",
                    format!(
                        "File already exists: {}. It was not overwritten.",
                        output.file_name().unwrap_or_default().to_string_lossy()
                    ),
                ));
            }
            return Err(error);
        }
        job.output_path = Some(path_text(&output));
        job.file_hash = Some(hash);
        let metadata = tokio::fs::symlink_metadata(&output).await?;
        if !metadata.is_file() {
            return Err(Error::new(
                "UNSAFE_PATH",
                "The published path is no longer a regular file.",
            ));
        }
        self.complete(job, &info, &metadata)?;
        self.cleanup_completed(job).await;
        Ok(())
    }

    async fn reuse_audio(
        &self,
        job: &Job,
        staging: &Path,
        cancel: CancellationToken,
    ) -> Result<Option<ProcessedAudio>> {
        let options = job.download_options.as_ref();
        if job.destination.is_none()
            && options.is_none_or(|options| {
                options.output_root.is_none() && options.output_reservation.is_none()
            })
        {
            return Ok(None);
        }
        let requested = effective_tuning(options);
        for duplicate in self.store.duplicates_for(&job.track)? {
            if !compatible_format(&duplicate, &job.format, |path| {
                self.store.has_original_output(path)
            })? {
                continue;
            }
            let metadata = match tokio::fs::symlink_metadata(&duplicate.path).await {
                Ok(value) => value,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if !index_matches_file(&duplicate, &metadata)? {
                continue;
            }
            let source_hash = hash_path(Path::new(&duplicate.path)).await?;
            if duplicate
                .hash
                .as_ref()
                .is_some_and(|expected| expected != &source_hash)
            {
                continue;
            }
            let completed = self.store.completed_job_at(&duplicate.path, &job.format)?;
            if !compatible_saved_tuning(&requested, completed.as_ref(), |hash| {
                Ok(hash == source_hash)
            })? {
                continue;
            }
            check_cancel(&cancel)?;
            let extension = Path::new(&duplicate.path)
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let file = staging.join(format!("reused-{}.{}", Uuid::new_v4(), extension));
            self.update_unpublished_attempt(
                &job.id,
                job.attempts,
                &cancel,
                &JobPatch {
                    progress: Patch::Value(Progress {
                        stage: "Copying existing library audio".into(),
                        ..Progress::default()
                    }),
                    ..JobPatch::default()
                },
            )?;
            self.changed();
            copy_exclusive(Path::new(&duplicate.path), &file).await?;
            check_cancel(&cancel)?;
            if hash_path(&file).await? != source_hash {
                return Err(Error::retryable(
                    "SOURCE_CHANGED",
                    "The source file changed during copying; retry.",
                ));
            }
            let (file, info) = if job.track.is_spotify_text_entry() {
                let source_info = match self.pipeline.probe_audio(&file, cancel.clone()).await {
                    Ok(info) => info,
                    Err(error) if error.is_cancelled() => return Err(error),
                    Err(_) => continue,
                };
                if source_info.tags.get("album") == job.track.album.as_ref() {
                    (file, source_info)
                } else {
                    let tagged = staging.join(format!("retagged-{}.{}", Uuid::new_v4(), extension));
                    let tagged_info = match self
                        .pipeline
                        .retag_album(&file, &tagged, job.track.album.as_deref(), cancel.clone())
                        .await
                    {
                        Ok(info) => info,
                        Err(error) if error.is_cancelled() => return Err(error),
                        Err(_) => continue,
                    };
                    if tagged_info.tags.get("album") != job.track.album.as_ref()
                        || tagged_info.codec != source_info.codec
                        || (source_info.has_artwork && !tagged_info.has_artwork)
                    {
                        continue;
                    }
                    (tagged, tagged_info)
                }
            } else {
                (
                    file,
                    MediaAudioInfo {
                        duration: duplicate.duration,
                        codec: duplicate.codec,
                        bitrate: duplicate.bitrate,
                        tags: Default::default(),
                        has_artwork: false,
                    },
                )
            };
            check_cancel(&cancel)?;
            self.store.add_history(
                job,
                "reused",
                "Copied compatible library audio without re-encoding.",
            )?;
            return Ok(Some(ProcessedAudio {
                file,
                extension,
                info,
            }));
        }
        Ok(None)
    }

    fn complete(&self, job: &Job, info: &AudioInfo, metadata: &Metadata) -> Result<()> {
        let file = job
            .output_path
            .clone()
            .ok_or_else(|| Error::new("RECOVERY", "Missing publication path."))?;
        let track = LibraryTrack {
            id: Uuid::new_v4().to_string(),
            path: file.clone(),
            title: job.track.title.clone(),
            artist: job
                .track
                .artist
                .clone()
                .unwrap_or_else(|| "Unknown Artist".into()),
            album: job.track.album.clone().unwrap_or_default(),
            duration: info.duration,
            codec: info.codec.clone(),
            bitrate: info.bitrate,
            size: metadata.len(),
            mtime: mtime_ms(metadata)?,
            source_key: Some(job.track.key.clone()),
            isrc: job.track.isrc.clone(),
            hash: job.file_hash.clone(),
        };
        self.store.transaction(|tx| {
            let valid = current_attempt(tx, &job.id, job.attempts)?.is_some_and(|current| {
                current.output_path == job.output_path && current.file_hash == job.file_hash
            });
            if !valid {
                return Err(Error::new(
                    "RECOVERY",
                    "The saved publication record changed.",
                ));
            }
            tx.upsert_track(&track)?;
            tx.update_job(
                &job.id,
                &JobPatch {
                    status: Patch::Value("completed".into()),
                    error: Patch::Null,
                    progress: Patch::Value(Progress {
                        percent: Some(100.0),
                        stage: "completed".into(),
                        ..Progress::default()
                    }),
                    ..JobPatch::default()
                },
            )?;
            if let Some(destination) = &job.destination {
                tx.mark_skip_report_pending(destination, &job.id)?;
                manifest::mark_pending(tx, destination)?;
            }
            tx.add_history(job, "completed", &file)
        })
    }

    fn staging_directory(&self, id: &str) -> Result<PathBuf> {
        if id.len() != 36
            || !id
                .bytes()
                .all(|ch| ch.is_ascii_digit() || matches!(ch, b'a'..=b'f' | b'-'))
        {
            return Err(Error::new("UNSAFE_PATH", "Invalid staging identity."));
        }
        Ok(self.state_dir.join("staging").join(id))
    }

    async fn cleanup(&self, id: &str) -> Result<()> {
        remove_staging(tokio::fs::remove_dir_all(self.staging_directory(id)?).await)
    }

    async fn cleanup_completed(&self, job: &Job) {
        if let Err(error) = self.cleanup(&job.id).await {
            let _ = self
                .store
                .add_history(job, "cleanup-warning", &redact(&error.message));
        }
    }

    pub async fn sync_playlists(&self) -> Result<()> {
        self.playlists
            .sync(&self.store, self.settings()?.downloads_dir)
            .await
    }

    async fn sync_manifest(&self, job: &Job) {
        let Some(destination) = &job.destination else {
            return;
        };
        if let Err(error) = manifest::sync(&self.store, destination).await {
            let _ = self
                .store
                .add_history(job, "manifest-warning", &redact(&error.message));
        }
        self.sync_skip_report(destination, Some(job), Some(&job.id))
            .await;
    }

    async fn sync_skip_report(
        &self,
        destination: &musicdl_core::types::CollectionDestination,
        job: Option<&Job>,
        skipped_job: Option<&str>,
    ) {
        let (status, message) =
            match manifest::sync_skip_report(&self.store, destination, skipped_job).await {
                Ok(None) => return,
                Ok(Some(path)) => (
                    "skip-report",
                    format!("Playlist skip report: {}", path.display()),
                ),
                Err(error) => (
                    "skip-report-warning",
                    format!("Could not write skipped.json. {}", error.message),
                ),
            };
        let message = redact(&message);
        if let Some(job) = job {
            let _ = self.store.add_history(job, status, &message);
        }
        eprintln!("MusicDL: {message}");
    }
}

fn remove_staging(result: std::io::Result<()>) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn verified_publication(job: &Job) -> Result<Option<Metadata>> {
    let (Some(output), Some(expected)) = (&job.output_path, &job.file_hash) else {
        return Ok(None);
    };
    let metadata = match tokio::fs::symlink_metadata(output).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_file() && hash_path(Path::new(output)).await? == *expected {
        Ok(Some(metadata))
    } else {
        Ok(None)
    }
}

async fn hash_path(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || hash_file(path))
        .await
        .map_err(|error| Error::new("IO", error.to_string()))?
}
