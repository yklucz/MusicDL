use crate::collections::collection_directory;
use musicdl_core::{
    error::{Error, Result},
    safety::{ensure_safe_parent, exists, hash_file, redact},
    store::{Store, StoreTransaction},
    types::{CollectionDestination, DownloadSelection, DownloadSource, Job, Track},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const FILE: &str = "musicdl-manifest.json";
const SKIPPED_FILE: &str = "skipped.json";
const MAX_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) fn is_spotify_playlist(url: &str, kind: &str) -> bool {
    kind == "playlist"
        && url::Url::parse(url).is_ok_and(|url| url.host_str() == Some("open.spotify.com"))
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Manifest {
    version: u32,
    collection_key: String,
    tracks: Vec<Entry>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    track_key: String,
    title: String,
    position: Option<f64>,
    format: String,
    status: String,
    file: Option<String>,
    sha256: Option<String>,
    confidence: Option<u64>,
    youtube_url: Option<String>,
    detail: Option<String>,
}

impl Manifest {
    pub(crate) fn read(destination: &CollectionDestination) -> Result<Option<Self>> {
        let directory = collection_directory(destination)?;
        let path = directory.join(FILE);
        let metadata = match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            value => value?,
        };
        if !metadata.is_file()
            || metadata.len() > MAX_BYTES
            || fs::symlink_metadata(directory)?.file_type().is_symlink()
        {
            return Err(occupied());
        }
        let mut bytes = Vec::new();
        File::open(&path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        let manifest: Self = serde_json::from_slice(&bytes).map_err(|_| occupied())?;
        if bytes.len() as u64 > MAX_BYTES
            || manifest.version != 1
            || manifest.collection_key != destination.key
        {
            return Err(occupied());
        }
        Ok(Some(manifest))
    }

    pub(crate) fn completed_files<'a>(
        &'a self,
        directory: &'a Path,
        track: &'a Track,
        format: &'a str,
    ) -> impl Iterator<Item = (PathBuf, &'a str)> + 'a {
        self.tracks.iter().filter_map(move |entry| {
            if entry.track_key != track.key || entry.format != format || entry.status != "completed"
            {
                return None;
            }
            let (name, hash) = (entry.file.as_deref()?, entry.sha256.as_deref()?);
            let mut parts = Path::new(name).components();
            if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
                return None;
            }
            Some((directory.join(name), hash))
        })
    }

    pub(crate) fn verified_files(
        &self,
        directory: &Path,
        track: &Track,
        format: &str,
    ) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for (path, hash) in self.completed_files(directory, track, format) {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() && hash_file(&path)? == hash => paths.push(path),
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
        }
        Ok(paths)
    }

    fn update(&mut self, job: Job) {
        let file = job
            .output_path
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        let album_variant = job.track.is_spotify_text_entry() && job.status == "completed";
        let entry = Entry {
            track_key: job.track.key,
            title: job.track.title,
            position: job.track.collection_position,
            format: job.format,
            status: job.status,
            file,
            sha256: job.file_hash,
            confidence: job
                .track
                .extra
                .get("matchConfidence")
                .and_then(serde_json::Value::as_u64),
            youtube_url: job
                .track
                .extra
                .get("matchedYouTubeUrl")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            detail: job.error,
        };
        if let Some(existing) = self.tracks.iter_mut().find(|prior| {
            prior.track_key == entry.track_key
                && prior.format == entry.format
                && (!album_variant || prior.status != "completed" || prior.file == entry.file)
        }) {
            if existing.status != "completed" || entry.status == "completed" {
                *existing = entry;
            }
        } else {
            self.tracks.push(entry);
        }
    }
}

fn occupied() -> Error {
    Error::new(
        "EXISTS",
        "The collection manifest path contains an unrecognized file.",
    )
}

fn write(tx: &StoreTransaction<'_>, destination: &CollectionDestination) -> Result<()> {
    let jobs = tx.collection_download_results(destination)?;
    if jobs.is_empty() {
        return tx.set_collection_manifest_pending(destination, false);
    }
    let directory = collection_directory(destination)?;
    let path = directory.join(FILE);
    ensure_safe_parent(&destination.root, &path)?;
    let saved = Manifest::read(destination)?;
    let replace = saved.is_some();
    let mut manifest = saved.clone().unwrap_or_else(|| Manifest {
        version: 1,
        collection_key: destination.key.clone(),
        tracks: Vec::new(),
    });
    for job in jobs {
        manifest.update(job);
    }
    manifest.tracks.sort_by(|a, b| {
        a.position
            .unwrap_or(f64::MAX)
            .total_cmp(&b.position.unwrap_or(f64::MAX))
    });
    if saved.as_ref() == Some(&manifest) {
        return tx.set_collection_manifest_pending(destination, false);
    }
    let mut staged = NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut staged, &manifest)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    if replace {
        // Only update a recognized MusicDL manifest in this reserved folder.
        if Manifest::read(destination)? != saved {
            return Err(Error::new(
                "FILE_CHANGED",
                "The playlist manifest changed before publication.",
            ));
        }
        staged
            .persist(path)
            .map_err(|error| Error::from(error.error))?;
    } else {
        staged
            .persist_noclobber(path)
            .map_err(|error| Error::from(error.error))?;
    }
    tx.set_collection_manifest_pending(destination, false)
}

pub(crate) fn mark_pending(
    tx: &StoreTransaction<'_>,
    destination: &CollectionDestination,
) -> Result<()> {
    if is_spotify_playlist(&destination.url, &destination.kind) {
        tx.set_collection_manifest_pending(destination, true)?;
    }
    Ok(())
}

pub(crate) async fn sync(store: &Store, destination: &CollectionDestination) -> Result<()> {
    if !is_spotify_playlist(&destination.url, &destination.kind) {
        return Ok(());
    }
    let store = store.clone();
    let destination = destination.clone();
    tokio::task::spawn_blocking(move || store.transaction(|tx| write(tx, &destination)))
        .await
        .map_err(|e| Error::new("IO", e.to_string()))?
}

pub(crate) async fn recover(
    store: &Store,
    destination: &CollectionDestination,
    pending: bool,
) -> Result<()> {
    if !is_spotify_playlist(&destination.url, &destination.kind) {
        return Ok(());
    }
    let directory = collection_directory(destination)?;
    match tokio::fs::symlink_metadata(&directory).await {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(Error::new(
                "UNSAFE_PATH",
                "The collection folder is not a regular directory.",
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let path = directory.join(FILE);
    if !pending {
        match tokio::fs::symlink_metadata(&path).await {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    sync(store, destination).await
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SkippedTrack {
    title: String,
    artist: Option<String>,
    best_candidate_title: Option<String>,
    best_candidate_url: Option<String>,
    best_score: Option<u64>,
    reason: String,
}

impl SkippedTrack {
    fn new(track: &Track, reason: &str, best_score: Option<u64>) -> Self {
        Self {
            title: track.title.clone(),
            artist: track.artist.clone(),
            best_candidate_title: None,
            best_candidate_url: None,
            best_score,
            reason: redact(reason),
        }
    }

    fn from_job(job: &Job, reused: bool) -> Option<Self> {
        match job.status.as_str() {
            "completed" if reused => Some(Self::new(
                &job.track,
                "Already queued; download completed.",
                None,
            )),
            "failed" | "cancelled" => Some(Self::new(
                &job.track,
                job.error.as_deref().unwrap_or("Download did not complete."),
                None,
            )),
            "skipped" => {
                let mut entry = Self::new(
                    &job.track,
                    job.error.as_deref().unwrap_or("Track was skipped."),
                    job.track
                        .extra
                        .get("matchConfidence")
                        .and_then(serde_json::Value::as_u64),
                );
                entry.best_candidate_title = job
                    .track
                    .extra
                    .get("bestCandidateTitle")
                    .and_then(serde_json::Value::as_str)
                    .map(redact);
                entry.best_candidate_url = job
                    .track
                    .extra
                    .get("bestCandidateUrl")
                    .and_then(serde_json::Value::as_str)
                    .map(redact);
                Some(entry)
            }
            _ => None,
        }
    }
}

pub(crate) fn register_skip_run(
    tx: &StoreTransaction<'_>,
    destination: &CollectionDestination,
    selection: &[DownloadSelection],
) -> Result<()> {
    if destination.kind == "playlist" {
        tx.save_collection_skip_run(destination, selection)?;
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReportFile {
    name: String,
    hash: String,
}

#[derive(Default, Deserialize, Serialize)]
struct ReportPublication {
    written: Option<ReportFile>,
    pending: Option<ReportFile>,
}

struct PreparedReport {
    file: ReportFile,
    bytes: Vec<u8>,
}

fn report_contents(
    tx: &StoreTransaction<'_>,
    destination: &CollectionDestination,
    skipped_job: Option<&str>,
) -> Result<Option<Vec<u8>>> {
    let Some((mut rows, selection)) =
        tx.collection_skip_run::<Vec<SkippedTrack>>(destination, skipped_job)?
    else {
        return Ok(None);
    };
    if let Some(selection) = selection {
        for item in selection {
            let row = match item.source {
                DownloadSource::File { .. } => {
                    Some(SkippedTrack::new(&item.track, "Already downloaded.", None))
                }
                DownloadSource::Job { id, reused } => match tx.job(&id)? {
                    Some(job) => SkippedTrack::from_job(&job, reused),
                    None => Some(SkippedTrack::new(
                        &item.track,
                        "The queued job is no longer available.",
                        None,
                    )),
                },
            };
            rows.extend(row);
        }
    } else {
        rows.extend(
            tx.collection_skips(destination)?
                .iter()
                .filter_map(|job| SkippedTrack::from_job(job, false)),
        );
    }
    let mut bytes = serde_json::to_vec_pretty(&rows)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::new(
            "REPORT_LIMIT",
            "The skipped report exceeds 8 MiB.",
        ));
    }
    Ok(Some(bytes))
}

fn report_matches(directory: &Path, file: &ReportFile) -> Result<bool> {
    let mut components = Path::new(&file.name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(Error::new("UNSAFE_PATH", "Invalid saved report filename."));
    }
    let path = directory.join(&file.name);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_BYTES => {
            let mut bytes = Vec::new();
            File::open(path)?
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)?;
            Ok(format!("{:x}", Sha256::digest(bytes)) == file.hash)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn prepare_report(
    tx: &StoreTransaction<'_>,
    destination: &CollectionDestination,
    skipped_job: Option<&str>,
) -> Result<Option<PreparedReport>> {
    let Some(bytes) = report_contents(tx, destination, skipped_job)? else {
        return Ok(None);
    };
    let directory = collection_directory(destination)?;
    ensure_safe_parent(&destination.root, directory.join(SKIPPED_FILE))?;
    let mut saved: ReportPublication = tx.skip_report_publication(destination)?.unwrap_or_default();
    let hash = format!("{:x}", Sha256::digest(&bytes));
    let mut existing = None;
    // After an interrupted acknowledgement, the pending file can already be on disk.
    for candidate in [&saved.pending, &saved.written].into_iter().flatten() {
        if candidate.hash == hash && report_matches(&directory, candidate)? {
            existing = Some(candidate.clone());
            break;
        }
    }
    let file = if let Some(file) = existing {
        file
    } else {
        let name = if !exists(directory.join(SKIPPED_FILE))? {
            SKIPPED_FILE.to_owned()
        } else if !exists(directory.join("skipped.musicdl.json"))? {
            "skipped.musicdl.json".to_owned()
        } else {
            format!("skipped.musicdl-{}.json", Uuid::new_v4())
        };
        ReportFile { name, hash }
    };
    saved.pending = Some(file.clone());
    tx.save_skip_report_publication(destination, &saved, false)?;
    Ok(Some(PreparedReport { file, bytes }))
}

fn publish_report(
    tx: &StoreTransaction<'_>,
    destination: &CollectionDestination,
    prepared: PreparedReport,
) -> Result<Option<PathBuf>> {
    // Keep the same SQLite write lock through publication. A newer selection or
    // skip may have superseded this preparation since its journal was committed.
    let state: ReportPublication = tx.skip_report_publication(destination)?.unwrap_or_default();
    if state.pending.as_ref() != Some(&prepared.file)
        || report_contents(tx, destination, None)?.as_ref() != Some(&prepared.bytes)
    {
        return Ok(None);
    }
    let directory = collection_directory(destination)?;
    let path = directory.join(&prepared.file.name);
    ensure_safe_parent(&destination.root, &path)?;
    if !report_matches(&directory, &prepared.file)? {
        let mut staged = NamedTempFile::new_in(&directory)?;
        staged.write_all(&prepared.bytes)?;
        staged.as_file().sync_all()?;
        // An external editor can change a file between any checksum and rename.
        // Publish a new version exclusively, even if we wrote the previous one.
        staged
            .persist_noclobber(&path)
            .map_err(|error| Error::from(error.error))?;
    }
    tx.save_skip_report_publication(
        destination,
        &ReportPublication {
            written: Some(prepared.file),
            pending: None,
        },
        true,
    )?;
    Ok(Some(path))
}

pub(crate) async fn sync_skip_report(
    store: &Store,
    destination: &CollectionDestination,
    skipped_job: Option<&str>,
) -> Result<Option<PathBuf>> {
    if destination.kind != "playlist" {
        return Ok(None);
    }
    let store = store.clone();
    let destination = destination.clone();
    let skipped_job = skipped_job.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let prepared =
            store.transaction(|tx| prepare_report(tx, &destination, skipped_job.as_deref()))?;
        match prepared {
            Some(prepared) => store.transaction(|tx| publish_report(tx, &destination, prepared)),
            None => Ok(None),
        }
    })
    .await
    .map_err(|error| Error::new("IO", error.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        collections::reserve_collection_folder,
        manager::DownloadManager,
        source::{DownloadPipeline, PipelineOutput, ProgressHandler},
    };
    use musicdl_core::{
        settings::defaults,
        store::{JobPatch, Patch},
        types::Collection,
    };
    use serde_json::{Value, json};
    use std::sync::{Arc, RwLock};
    use tokio_util::sync::CancellationToken;

    struct Fixture {
        root: tempfile::TempDir,
        store: Store,
        collection: Collection,
        destination: CollectionDestination,
    }

    impl Fixture {
        async fn new() -> Result<Self> {
            let root = tempfile::tempdir()?;
            let store = Store::open(root.path().join("musicdl.sqlite"))?;
            let collection = Collection {
                id: "playlist".into(),
                url: "https://open.spotify.com/playlist/fixture".into(),
                title: "Fixture playlist".into(),
                kind: "playlist".into(),
                ..Collection::default()
            };
            let destination = reserve_collection_folder(&store, root.path(), &collection).await?;
            Ok(Self {
                root,
                store,
                collection,
                destination,
            })
        }

        fn job(&self, title: &str) -> Result<Job> {
            let mut track = Track {
                key: title.into(),
                title: title.into(),
                artist: Some("Fixture artist".into()),
                ..Track::default()
            };
            track.extra.insert("matchConfidence".into(), 72.into());
            let job = Job {
                id: title.into(),
                track,
                status: "queued".into(),
                format: "mp3".into(),
                destination: Some(self.destination.clone()),
                ..Job::default()
            };
            self.store.add_job(&job)?;
            Ok(job)
        }

        async fn start_report(&self, job: &Job) -> Result<()> {
            self.store.transaction(|tx| {
                register_skip_run(
                    tx,
                    &self.destination,
                    &[DownloadSelection {
                        track: job.track.clone(),
                        source: DownloadSource::Job {
                            id: job.id.clone(),
                            reused: false,
                        },
                    }],
                )
            })?;
            sync_skip_report(&self.store, &self.destination, None)
                .await
                .map(|_| ())
        }

        fn complete(&self, job: &Job) -> Result<()> {
            self.store.update_job(
                &job.id,
                &JobPatch {
                    status: Patch::Value("completed".into()),
                    ..JobPatch::default()
                },
            )
        }

        async fn seed_empty_report(&self) -> Result<()> {
            let job = self.job("Earlier completed song")?;
            self.complete(&job)?;
            self.start_report(&job).await
        }

        fn report(&self) -> Result<Value> {
            let store = Store::open(self.root.path().join("musicdl.sqlite"))?;
            let file = store
                .transaction(|tx| {
                    tx.skip_report_publication::<ReportPublication>(&self.destination)
                })?
                .unwrap()
                .written
                .unwrap();
            let path = Path::new(&self.destination.directory).join(file.name);
            Ok(serde_json::from_slice(&fs::read(path)?)?)
        }
    }

    #[tokio::test]
    async fn another_database_connection_reports_the_skipped_job_and_reason() -> Result<()> {
        let fixture = Fixture::new().await?;
        let job = fixture.job("Unmatched song")?;
        fixture.start_report(&job).await?;
        fixture.store.close()?;

        let worker = Store::open(fixture.root.path().join("musicdl.sqlite"))?;
        mark_skipped(&worker, &job)?;
        sync_skip_report(&worker, &fixture.destination, Some(&job.id)).await?;
        assert_eq!(
            fixture.report()?,
            json!([{
                "title": "Unmatched song",
                "artist": "Fixture artist",
                "bestCandidateTitle": null,
                "bestCandidateUrl": null,
                "bestScore": 72,
                "reason": "No reliable YouTube match found."
            }])
        );
        Ok(())
    }

    #[tokio::test]
    async fn resubmitted_jobs_follow_their_real_outcome_in_one_final_report() -> Result<()> {
        let fixture = Fixture::new().await?;
        let mut settings = defaults(fixture.root.path());
        settings.downloads_dir = fixture.root.path().to_string_lossy().into_owned();
        let manager = DownloadManager::new(
            fixture.store.clone(),
            Arc::new(RwLock::new(settings)),
            Arc::new(UnusedPipeline),
            fixture.root.path().into(),
        );
        let tracks = (0..40)
            .map(|index| Track {
                key: format!("track:{index}"),
                title: format!("Song {index}"),
                ..Track::default()
            })
            .collect::<Vec<_>>();
        let first = manager
            .enqueue(&tracks, "mp3", None, Some(&fixture.collection))
            .await?;
        let repeated = manager
            .enqueue(&tracks, "mp3", None, Some(&fixture.collection))
            .await?;
        assert_eq!(first.added.len(), 40);
        assert!(repeated.added.is_empty());
        assert_eq!(repeated.skipped.len(), 40);
        fixture.store.close()?;

        let worker = Store::open(fixture.root.path().join("musicdl.sqlite"))?;
        let mut reports = Vec::new();
        for job in first.added.iter().rev() {
            mark_skipped(&worker, job)?;
            reports.extend(sync_skip_report(&worker, &fixture.destination, Some(&job.id)).await?);
        }
        assert_eq!(reports.len(), 1);
        let report = fixture.report()?;
        let entries = report.as_array().unwrap();
        assert_eq!(entries.len(), 40);
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(entry["title"], format!("Song {index}"));
            assert_eq!(entry["reason"], "No reliable YouTube match found.");
        }
        let num_files = fs::read_dir(&fixture.destination.directory)?.count();
        assert_eq!(num_files, 1);
        Ok(())
    }

    fn mark_skipped(store: &Store, job: &Job) -> Result<()> {
        store.transaction(|tx| {
            tx.update_job(
                &job.id,
                &JobPatch {
                    status: Patch::Value("skipped".into()),
                    error: Patch::Value("No reliable YouTube match found.".into()),
                    ..JobPatch::default()
                },
            )?;
            tx.mark_skip_report_pending(job.destination.as_ref().unwrap(), &job.id)
        })
    }

    #[tokio::test]
    async fn writes_empty_report_when_no_tracks_are_skipped() -> Result<()> {
        let fixture = Fixture::new().await?;
        let job = fixture.job("Matched song")?;
        fixture.start_report(&job).await?;
        assert!(
            !Path::new(&fixture.destination.directory)
                .join(SKIPPED_FILE)
                .exists()
        );
        fixture.complete(&job)?;
        sync_skip_report(&fixture.store, &fixture.destination, Some(&job.id)).await?;
        assert_eq!(fixture.report()?, json!([]));
        Ok(())
    }

    #[tokio::test]
    async fn rerun_publishes_a_new_report_and_ignores_older_jobs() -> Result<()> {
        let fixture = Fixture::new().await?;
        let old = fixture.job("Old song")?;
        mark_skipped(&fixture.store, &old)?;
        fixture.start_report(&old).await?;
        assert_eq!(fixture.report()?[0]["title"], "Old song");
        let first_path = Path::new(&fixture.destination.directory).join(SKIPPED_FILE);
        let original_bytes = fs::read(&first_path)?;

        let current = fixture.job("New song")?;
        fixture.start_report(&current).await?;
        fixture.complete(&current)?;
        assert!(
            sync_skip_report(&fixture.store, &fixture.destination, Some(&old.id))
                .await?
                .is_none()
        );
        sync_skip_report(&fixture.store, &fixture.destination, Some(&current.id)).await?;
        assert_eq!(fixture.report()?, json!([]));
        assert_eq!(fs::read(first_path)?, original_bytes);
        Ok(())
    }

    #[tokio::test]
    async fn preserves_unowned_json_and_earlier_fallback_reports() -> Result<()> {
        let fixture = Fixture::new().await?;
        let job = fixture.job("Song")?;
        let directory = Path::new(&fixture.destination.directory);
        let path = directory.join(SKIPPED_FILE);
        let alternate = directory.join("skipped.musicdl.json");
        let original =
            br#"[{"title":"Personal note","reason":"Keep this","annotation":"fixture"}]"#;
        fs::write(&path, original)?;
        fixture.seed_empty_report().await?;
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read(&alternate)?, b"[]\n");

        fixture.start_report(&job).await?;
        mark_skipped(&fixture.store, &job)?;
        let latest = sync_skip_report(&fixture.store, &fixture.destination, Some(&job.id))
            .await?
            .unwrap();
        assert_ne!(latest, alternate);
        assert_eq!(fs::read(path)?, original);
        assert_eq!(fs::read(alternate)?, b"[]\n");
        let report: Value = serde_json::from_slice(&fs::read(latest)?)?;
        assert_eq!(report[0]["title"], "Song");
        Ok(())
    }

    #[tokio::test]
    async fn preserves_edited_reports_and_occupied_fallback_names() -> Result<()> {
        let fixture = Fixture::new().await?;
        fixture.seed_empty_report().await?;
        let job = fixture.job("Song")?;
        fixture.start_report(&job).await?;
        mark_skipped(&fixture.store, &job)?;
        let directory = Path::new(&fixture.destination.directory);
        let original = directory.join(SKIPPED_FILE);
        let occupied = directory.join("skipped.musicdl.json");
        // The content remains valid JSON, but it no longer matches the saved checksum.
        fs::write(&original, b"[]")?;
        fs::create_dir(&occupied)?;
        let latest = sync_skip_report(&fixture.store, &fixture.destination, Some(&job.id))
            .await?
            .unwrap();
        assert_ne!(latest, original);
        assert_ne!(latest, occupied);
        assert_eq!(fs::read(original)?, b"[]");
        assert!(occupied.is_dir());
        Ok(())
    }

    #[tokio::test]
    async fn preserves_a_report_edited_after_preparation() -> Result<()> {
        let fixture = Fixture::new().await?;
        fixture.seed_empty_report().await?;
        let job = fixture.job("Song")?;
        fixture.start_report(&job).await?;
        mark_skipped(&fixture.store, &job)?;
        let prepared = fixture
            .store
            .transaction(|tx| prepare_report(tx, &fixture.destination, None))?
            .unwrap();
        let path = Path::new(&fixture.destination.directory).join(SKIPPED_FILE);
        fs::write(&path, b"[]")?;
        let latest = fixture
            .store
            .transaction(|tx| publish_report(tx, &fixture.destination, prepared))?;
        assert_eq!(latest, Some(path.with_file_name("skipped.musicdl.json")));
        assert_eq!(fixture.report()?[0]["title"], "Song");
        assert_eq!(fs::read(path)?, b"[]");
        Ok(())
    }

    #[tokio::test]
    async fn report_publication_preserves_a_file_created_after_preparation() -> Result<()> {
        let fixture = Fixture::new().await?;
        let job = fixture.job("Song")?;
        fixture.start_report(&job).await?;
        mark_skipped(&fixture.store, &job)?;
        let prepared = fixture
            .store
            .transaction(|tx| prepare_report(tx, &fixture.destination, None))?
            .unwrap();
        let occupied = Path::new(&fixture.destination.directory).join(&prepared.file.name);
        fs::write(&occupied, b"external edit")?;

        assert!(
            fixture
                .store
                .transaction(|tx| publish_report(tx, &fixture.destination, prepared))
                .is_err()
        );
        assert_eq!(fs::read(&occupied)?, b"external edit");
        assert_eq!(fixture.store.pending_skip_reports()?.len(), 1);
        let latest = sync_skip_report(&fixture.store, &fixture.destination, None)
            .await?
            .unwrap();
        assert_ne!(latest, occupied);
        assert_eq!(fs::read(occupied)?, b"external edit");
        assert_eq!(fixture.report()?[0]["title"], "Song");
        Ok(())
    }

    #[tokio::test]
    async fn prepared_report_cannot_overwrite_a_newer_selection() -> Result<()> {
        let fixture = Fixture::new().await?;
        let old = fixture.job("Old song")?;
        fixture.start_report(&old).await?;
        mark_skipped(&fixture.store, &old)?;
        let prepared = fixture
            .store
            .transaction(|tx| prepare_report(tx, &fixture.destination, None))?
            .unwrap();
        let current = fixture.job("Current song")?;
        fixture.complete(&current)?;
        fixture.start_report(&current).await?;

        assert!(
            fixture
                .store
                .transaction(|tx| publish_report(tx, &fixture.destination, prepared))?
                .is_none()
        );
        assert_eq!(fixture.report()?, json!([]));
        Ok(())
    }

    fn block_report_acknowledgement(fixture: &Fixture) -> Result<rusqlite::Connection> {
        let connection = rusqlite::Connection::open(fixture.root.path().join("musicdl.sqlite"))?;
        connection.execute_batch(
            "CREATE TRIGGER deny_report_ack BEFORE UPDATE OF report_pending ON collection_skip_runs
             WHEN NEW.report_pending=0 BEGIN SELECT RAISE(ABORT, 'fixture report failure'); END;",
        )?;
        Ok(connection)
    }

    #[tokio::test]
    async fn startup_recognizes_report_published_before_database_acknowledgement() -> Result<()> {
        let fixture = Fixture::new().await?;
        fixture.seed_empty_report().await?;
        let job = fixture.job("Unmatched song")?;
        fixture.start_report(&job).await?;
        mark_skipped(&fixture.store, &job)?;
        assert!(!fixture.store.has_pending_jobs()?);

        let connection = block_report_acknowledgement(&fixture)?;
        let error = sync_skip_report(&fixture.store, &fixture.destination, Some(&job.id))
            .await
            .unwrap_err();
        assert!(error.message.contains("fixture report failure"));
        assert_eq!(fixture.store.pending_skip_reports()?.len(), 1);
        assert_eq!(fixture.report()?, json!([]));
        let latest = Path::new(&fixture.destination.directory).join("skipped.musicdl.json");
        let report: Value = serde_json::from_slice(&fs::read(&latest)?)?;
        assert_eq!(report[0]["title"], "Unmatched song");
        connection.execute_batch("DROP TRIGGER deny_report_ack")?;
        fixture.store.close()?;

        let store = Store::open(fixture.root.path().join("musicdl.sqlite"))?;
        let manager = DownloadManager::new(
            store.clone(),
            Arc::new(RwLock::new(defaults(fixture.root.path()))),
            Arc::new(UnusedPipeline),
            fixture.root.path().into(),
        );
        manager.start().await?;
        let result = manager.drain(CancellationToken::new()).await;
        manager.stop().await?;
        result?;
        assert!(store.pending_skip_reports()?.is_empty());
        assert_eq!(fixture.report()?[0]["title"], "Unmatched song");
        let publication = store
            .transaction(|tx| {
                tx.skip_report_publication::<ReportPublication>(&fixture.destination)
            })?
            .unwrap();
        assert_eq!(
            latest.file_name().unwrap(),
            publication.written.unwrap().name.as_str()
        );
        assert!(publication.pending.is_none());
        Ok(())
    }

    struct UnusedPipeline;

    #[async_trait::async_trait]
    impl DownloadPipeline for UnusedPipeline {
        async fn run(
            &self,
            _: &mut Job,
            _: &Path,
            _: CancellationToken,
            _: ProgressHandler,
        ) -> Result<PipelineOutput> {
            panic!("the enqueue test must not start a download");
        }
    }

    #[tokio::test]
    async fn reports_write_failure_without_losing_completed_audio() -> Result<()> {
        let fixture = Fixture::new().await?;
        let completed = fixture.job("Completed song")?;
        let directory = Path::new(&fixture.destination.directory);
        let audio = directory.join("completed.mp3");
        fs::write(&audio, b"existing audio fixture")?;
        fixture.store.update_job(
            &completed.id,
            &JobPatch {
                status: Patch::Value("completed".into()),
                output_path: Patch::Value(audio.to_string_lossy().into_owned()),
                ..JobPatch::default()
            },
        )?;
        let _blocked = block_report_acknowledgement(&fixture)?;
        let mut settings = defaults(fixture.root.path());
        settings.downloads_dir = fixture.root.path().to_string_lossy().into_owned();
        let manager = DownloadManager::new(
            fixture.store.clone(),
            Arc::new(RwLock::new(settings)),
            Arc::new(UnusedPipeline),
            fixture.root.path().into(),
        );
        let result = manager
            .enqueue(
                &[Track {
                    key: "new".into(),
                    title: "New song".into(),
                    ..Track::default()
                }],
                "mp3",
                None,
                Some(&fixture.collection),
            )
            .await?;

        assert_eq!(result.added.len(), 1);
        manager.cancel(&result.added[0].id).await?;
        assert!(fixture.store.history(10)?.iter().any(|entry| {
            entry.status == "skip-report-warning" && entry.message.contains("skipped.json")
        }));
        assert_eq!(
            fixture.store.job(&completed.id)?.unwrap().status,
            "completed"
        );
        assert_eq!(fs::read(audio)?, b"existing audio fixture");
        Ok(())
    }
}
