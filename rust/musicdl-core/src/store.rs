use crate::{
    error::{Error, Result},
    safety::js_space,
    settings::private_directory,
    types::*,
};
use rusqlite::{Connection, ErrorCode, Params, Row, params, types::Value as SqlValue};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    cell::RefCell,
    collections::HashSet,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub use crate::types::{DownloadPlaylist, HistoryEntry};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS jobs (id TEXT PRIMARY KEY, track_key TEXT NOT NULL, track_json TEXT NOT NULL, format TEXT NOT NULL, status TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, next_attempt_at INTEGER NOT NULL DEFAULT 0, error TEXT, output_path TEXT, file_hash TEXT, batch_id TEXT, progress_json TEXT);
CREATE TABLE IF NOT EXISTS history (id INTEGER PRIMARY KEY AUTOINCREMENT, job_id TEXT NOT NULL, title TEXT NOT NULL, status TEXT NOT NULL, message TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS tracks (id TEXT PRIMARY KEY, path TEXT UNIQUE NOT NULL, title TEXT NOT NULL, artist TEXT NOT NULL, album TEXT NOT NULL, duration REAL NOT NULL, codec TEXT NOT NULL, bitrate REAL NOT NULL, size INTEGER NOT NULL, mtime REAL NOT NULL, source_key TEXT, isrc TEXT, hash TEXT);
CREATE INDEX IF NOT EXISTS tracks_source ON tracks(source_key); CREATE INDEX IF NOT EXISTS tracks_isrc ON tracks(isrc); CREATE INDEX IF NOT EXISTS tracks_hash ON tracks(hash);
CREATE INDEX IF NOT EXISTS tracks_isrc_normalized ON tracks(UPPER(isrc));
CREATE INDEX IF NOT EXISTS jobs_by_status ON jobs(status,created_at);
CREATE INDEX IF NOT EXISTS jobs_ready ON jobs(next_attempt_at,created_at) WHERE status IN ('queued','retrying');
CREATE INDEX IF NOT EXISTS jobs_original_output ON jobs(output_path) WHERE status='completed' AND format='original';
CREATE INDEX IF NOT EXISTS jobs_completed_output ON jobs(output_path,format) WHERE status='completed';
CREATE INDEX IF NOT EXISTS jobs_completed_hash ON jobs(file_hash) WHERE status='completed' AND file_hash IS NOT NULL;
CREATE TABLE IF NOT EXISTS playlists (id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS playlist_tracks (playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE, track_id TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE, position INTEGER NOT NULL, PRIMARY KEY(playlist_id,track_id), UNIQUE(playlist_id,position));
CREATE TABLE IF NOT EXISTS download_playlists (id TEXT PRIMARY KEY,name TEXT NOT NULL,tracks_json TEXT NOT NULL,playlist_id TEXT NOT NULL,output_path TEXT NOT NULL,status TEXT NOT NULL,error TEXT);
CREATE INDEX IF NOT EXISTS download_playlists_pending ON download_playlists(status) WHERE status='pending';
CREATE TABLE IF NOT EXISTS download_playlist_publications (batch_id TEXT PRIMARY KEY REFERENCES download_playlists(id) ON DELETE CASCADE, publication_json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS collection_destinations (collection_key TEXT NOT NULL, root TEXT NOT NULL, destination_json TEXT NOT NULL, path_key TEXT NOT NULL UNIQUE, PRIMARY KEY(collection_key,root));
CREATE TABLE IF NOT EXISTS collection_skip_runs (collection_key TEXT NOT NULL, root TEXT NOT NULL, job_ids_json TEXT NOT NULL, duplicates_json TEXT NOT NULL, report_pending INTEGER NOT NULL DEFAULT 1, report_publication_json TEXT, PRIMARY KEY(collection_key,root), FOREIGN KEY(collection_key,root) REFERENCES collection_destinations(collection_key,root) ON DELETE CASCADE);";
const ACTIVE_INDICES: &str = "CREATE UNIQUE INDEX IF NOT EXISTS jobs_active_unique
ON jobs(track_key,format,destination_key) WHERE reservation_key='' AND status IN ('queued','downloading','processing','retrying');
CREATE UNIQUE INDEX IF NOT EXISTS jobs_active_isrc ON jobs(UPPER(json_extract(track_json,'$.isrc')),format,destination_key)
WHERE reservation_key='' AND status IN ('queued','downloading','processing','retrying') AND json_extract(track_json,'$.isrc') IS NOT NULL AND json_extract(track_json,'$.isrc')<>'';
CREATE UNIQUE INDEX IF NOT EXISTS jobs_active_output ON jobs(reservation_key)
WHERE reservation_key<>'' AND status IN ('queued','downloading','processing','retrying');";

thread_local! { static ACTIVE: RefCell<HashSet<usize>> = RefCell::new(HashSet::new()); }
static SAVEPOINT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Patch<T> {
    #[default]
    Unchanged,
    Null,
    Value(T),
}

impl<T> From<T> for Patch<T> {
    fn from(value: T) -> Self {
        Self::Value(value)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobPatch {
    pub status: Patch<String>,
    pub attempts: Patch<u32>,
    pub next_attempt_at: Patch<i64>,
    pub error: Patch<String>,
    pub output_path: Patch<String>,
    pub file_hash: Patch<String>,
    pub progress: Patch<Progress>,
    pub track: Patch<Track>,
    pub audio_info: Patch<AudioInfo>,
}

#[derive(Clone)]
pub struct Store {
    connection: Arc<Mutex<Option<Connection>>>,
    library_writes: Arc<AtomicU64>,
}

pub struct StoreTransaction<'a> {
    connection: &'a Connection,
}

pub struct RecordedDownload {
    pub id: String,
    pub completed_file: Option<(String, String)>,
}

fn enable_wal(connection: &Connection) -> Result<()> {
    // SQLite can return BUSY immediately during a journal-mode change. Retry the
    // whole pragma outside a transaction so the other connection can finish opening.
    connection.busy_timeout(Duration::ZERO)?;
    let started = Instant::now();
    loop {
        match connection.pragma_update(None, "journal_mode", "WAL") {
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                let remaining = BUSY_TIMEOUT.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(error.into());
                }
                std::thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            result => return result.map_err(Into::into),
        }
    }
}

impl Store {
    /// Paths that may contain user files, including outputs from per-job overrides.
    pub fn stored_media_paths(database: &Path) -> Result<Vec<String>> {
        let connection =
            Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        all(
            &connection,
            "SELECT output_path FROM jobs WHERE output_path IS NOT NULL
             UNION SELECT path FROM tracks
             UNION SELECT output_path FROM download_playlists",
            [],
            |row| Ok(row.get(0)?),
        )
    }

    /// Open the download index without creating or upgrading an existing profile.
    pub fn recorded_downloads(database: &Path) -> Result<Vec<RecordedDownload>> {
        let connection =
            Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut query =
            connection.prepare("SELECT id, status, output_path, file_hash FROM jobs")?;
        Ok(query
            .query_map([], |row| {
                let output: Option<String> = row.get("output_path")?;
                let hash: Option<String> = row.get("file_hash")?;
                Ok(RecordedDownload {
                    id: row.get("id")?,
                    completed_file: if row.get::<_, String>("status")? == "completed" {
                        output.zip(hash)
                    } else {
                        None
                    },
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn open(file: impl AsRef<Path>) -> Result<Self> {
        let file = file.as_ref();
        if file != Path::new(":memory:") {
            private_directory(
                file.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?;
        }
        let mut connection = Connection::open(file)?;
        #[cfg(unix)]
        if file != Path::new(":memory:") {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
        }
        enable_wal(&connection)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        let library_writes = Arc::new(AtomicU64::new(0));
        let changes = library_writes.clone();
        connection.update_hook(Some(move |_, _: &str, table: &str, _| {
            if matches!(table, "tracks" | "playlists" | "playlist_tracks") {
                changes.fetch_add(1, Ordering::Relaxed);
            }
        }))?;
        let store = Self {
            connection: Arc::new(Mutex::new(Some(connection))),
            library_writes,
        };
        store.transaction(|tx| {
            tx.connection.execute_batch(SCHEMA)?;
            let job_columns = columns(tx.connection, "jobs")?;
            if !job_columns.contains("audio_info_json") { tx.connection.execute_batch("ALTER TABLE jobs ADD COLUMN audio_info_json TEXT")?; }
            if !job_columns.contains("download_options_json") { tx.connection.execute_batch("ALTER TABLE jobs ADD COLUMN download_options_json TEXT")?; }
            if !job_columns.contains("destination_json") {
                tx.connection.execute_batch("ALTER TABLE jobs ADD COLUMN destination_json TEXT; ALTER TABLE jobs ADD COLUMN destination_key TEXT NOT NULL DEFAULT ''; DROP INDEX IF EXISTS jobs_active_unique; DROP INDEX IF EXISTS jobs_active_isrc;")?;
            }
            if !job_columns.contains("reservation_key") {
                tx.connection.execute_batch(
                    "ALTER TABLE jobs ADD COLUMN reservation_key TEXT NOT NULL DEFAULT '';
                     DROP INDEX IF EXISTS jobs_active_unique;
                     DROP INDEX IF EXISTS jobs_active_isrc;",
                )?;
            }
            if !columns(tx.connection, "collection_destinations")?.contains("manifest_pending") {
                tx.connection.execute_batch(
                    "ALTER TABLE collection_destinations ADD COLUMN manifest_pending INTEGER NOT NULL DEFAULT 0;
                     UPDATE collection_destinations SET manifest_pending=1
                     WHERE json_extract(destination_json,'$.kind')='playlist'
                       AND json_extract(destination_json,'$.url') LIKE 'https://open.spotify.com/%'
                       AND (collection_key,root) IN (
                           SELECT json_extract(destination_json,'$.key'), json_extract(destination_json,'$.root')
                           FROM jobs WHERE status IN ('completed','skipped') AND destination_json IS NOT NULL
                       )",
                )?;
            }
            let skip_columns = columns(tx.connection, "collection_skip_runs")?;
            if !skip_columns.contains("report_pending") {
                tx.connection.execute_batch("ALTER TABLE collection_skip_runs ADD COLUMN report_pending INTEGER NOT NULL DEFAULT 1")?;
            }
            if !skip_columns.contains("report_publication_json") {
                tx.connection.execute_batch("ALTER TABLE collection_skip_runs ADD COLUMN report_publication_json TEXT")?;
            }
            if !skip_columns.contains("selection_json") {
                tx.connection.execute_batch("ALTER TABLE collection_skip_runs ADD COLUMN selection_json TEXT")?;
            }
            tx.connection.execute_batch(ACTIVE_INDICES)?;
            let columns = columns(tx.connection, "download_playlists")?;
            if !columns.contains("format") { tx.connection.execute_batch("ALTER TABLE download_playlists ADD COLUMN format TEXT NOT NULL DEFAULT 'mp3'")?; }
            if !columns.contains("destination_json") { tx.connection.execute_batch("ALTER TABLE download_playlists ADD COLUMN destination_json TEXT")?; }
            if !columns.contains("output_root") { tx.connection.execute_batch("ALTER TABLE download_playlists ADD COLUMN output_root TEXT")?; }
            if !columns.contains("selection_json") { tx.connection.execute_batch("ALTER TABLE download_playlists ADD COLUMN selection_json TEXT")?; }
            tx.connection.execute_batch("PRAGMA user_version=4")?;
            Ok(())
        })?;
        Ok(store)
    }

    fn with<T>(&self, work: impl FnOnce(&StoreTransaction<'_>) -> Result<T>) -> Result<T> {
        let id = Arc::as_ptr(&self.connection) as usize;
        if ACTIVE.with(|active| active.borrow().contains(&id)) {
            return Err(Error::new(
                "TRANSACTION",
                "Use the transaction handle for operations within this transaction.",
            ));
        }
        let connection = self
            .connection
            .lock()
            .map_err(|_| Error::new("STORE", "The database connection lock was poisoned."))?;
        let connection = connection
            .as_ref()
            .ok_or_else(|| Error::new("STORE_CLOSED", "The database is closed."))?;
        work(&StoreTransaction { connection })
    }

    pub fn transaction<T>(
        &self,
        work: impl FnOnce(&StoreTransaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with(|tx| {
            let _active = ActiveGuard::new(Arc::as_ptr(&self.connection) as usize);
            tx.transaction(work)
        })
    }

    pub fn close(&self) -> Result<()> {
        let id = Arc::as_ptr(&self.connection) as usize;
        if ACTIVE.with(|active| active.borrow().contains(&id)) {
            return Err(Error::new(
                "TRANSACTION",
                "Cannot close a database during its transaction.",
            ));
        }
        let mut connection = self
            .connection
            .lock()
            .map_err(|_| Error::new("STORE", "The database connection lock was poisoned."))?;
        if let Some(db) = connection.take()
            && let Err((db, error)) = db.close()
        {
            *connection = Some(db);
            return Err(error.into());
        }
        Ok(())
    }

    pub fn add_job(&self, job: &Job) -> Result<()> {
        self.with(|tx| tx.add_job(job))
    }
    pub fn job(&self, id: &str) -> Result<Option<Job>> {
        self.with(|tx| tx.job(id))
    }
    pub fn jobs(&self) -> Result<Vec<Job>> {
        self.with(|tx| tx.jobs())
    }
    pub fn ready_job_ids(&self, now: i64) -> Result<Vec<String>> {
        self.with(|tx| all(
            tx.connection,
            "SELECT id FROM jobs WHERE status IN ('queued','retrying') AND next_attempt_at<=? ORDER BY created_at,rowid",
            [now],
            |row| Ok(row.get(0)?),
        ))
    }
    pub fn job_is_cancelled(&self, id: &str) -> Result<bool> {
        self.with(|tx| {
            Ok(tx.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=? AND status='cancelled')",
                [id],
                |row| row.get(0),
            )?)
        })
    }
    pub fn job_has_active_attempt(&self, id: &str) -> Result<bool> {
        self.with(|tx| {
            Ok(tx.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=? AND status IN ('downloading','processing'))",
                [id],
                |row| row.get(0),
            )?)
        })
    }
    pub fn pending_skip_reports(&self) -> Result<Vec<CollectionDestination>> {
        self.with(|tx| {
            all(
                tx.connection,
                "SELECT d.destination_json FROM collection_skip_runs r
                 JOIN collection_destinations d USING (collection_key,root)
                 WHERE r.report_pending=1",
                [],
                |row| from_json(row, "destination_json"),
            )
        })
    }
    pub fn collection_manifest_candidates(&self) -> Result<Vec<(CollectionDestination, bool)>> {
        self.with(|tx| {
            all(
                tx.connection,
                "SELECT destination_json, manifest_pending FROM collection_destinations
                 WHERE manifest_pending=1 OR (collection_key,root) IN (
                     SELECT json_extract(destination_json,'$.key'),
                            json_extract(destination_json,'$.root')
                     FROM jobs WHERE status IN ('completed','skipped') AND destination_json IS NOT NULL
                 )",
                [],
                |row| Ok((from_json(row, "destination_json")?, row.get("manifest_pending")?)),
            )
        })
    }
    pub fn has_pending_jobs(&self) -> Result<bool> {
        self.with(|tx| Ok(tx.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE status IN ('queued','retrying','downloading','processing'))",
            [],
            |row| row.get(0),
        )?))
    }
    pub fn interrupted_jobs(&self) -> Result<Vec<Job>> {
        self.with(|tx| all(tx.connection,
            "SELECT * FROM jobs WHERE status IN ('downloading','processing') ORDER BY created_at,rowid", [], to_job))
    }
    pub fn pending_jobs(&self) -> Result<Vec<Job>> {
        self.with(|tx| all(tx.connection,
            "SELECT * FROM jobs WHERE status IN ('queued','retrying','downloading','processing') ORDER BY created_at,rowid", [], to_job))
    }
    pub fn dashboard_jobs(&self) -> Result<Vec<Job>> {
        self.with(|tx| all(tx.connection,
            "SELECT * FROM jobs WHERE status IN ('queued','retrying','downloading','processing','failed','cancelled') ORDER BY created_at,rowid", [], to_job))
    }
    pub fn has_original_output(&self, path: &str) -> Result<bool> {
        self.with(|tx| tx.has_original_output(path))
    }
    pub fn completed_job_at(&self, path: &str, format: &str) -> Result<Option<Job>> {
        self.with(|tx| tx.completed_job_at(path, format))
    }
    pub fn completed_artwork_at(&self, path: &str, file_hash: &str) -> Result<Option<String>> {
        self.with(|tx| {
            one(
                tx.connection,
                "SELECT json_extract(track_json,'$.artworkUrl') FROM jobs
                 WHERE status='completed' AND output_path=? AND file_hash=?
                 ORDER BY rowid DESC LIMIT 1",
                params![path, file_hash],
                |row| Ok(row.get::<_, Option<String>>(0)?),
            )
            .map(Option::flatten)
        })
    }
    pub fn completed_artwork_for_hash(&self, file_hash: &str) -> Result<Vec<String>> {
        self.with(|tx| {
            all(
                tx.connection,
                "SELECT DISTINCT json_extract(track_json,'$.artworkUrl') AS artwork FROM jobs
                 WHERE status='completed' AND file_hash=? AND output_path IS NOT NULL
                   AND artwork IS NOT NULL AND artwork <> ''",
                [file_hash],
                |row| Ok(row.get::<_, String>(0)?),
            )
        })
    }
    pub fn update_job(&self, id: &str, patch: &JobPatch) -> Result<()> {
        self.with(|tx| tx.update_job(id, patch))
    }
    pub fn active_duplicate(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
    ) -> Result<Option<Job>> {
        self.active_duplicate_at(track, format, destination, None)
    }
    pub fn active_duplicate_at(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
        output_root: Option<&str>,
    ) -> Result<Option<Job>> {
        self.with(|tx| tx.active_duplicate_at(track, format, destination, output_root))
    }
    pub fn collection_destination(
        &self,
        key: &str,
        root: &str,
    ) -> Result<Option<CollectionDestination>> {
        self.with(|tx| tx.collection_destination(key, root))
    }
    pub fn reserve_collection(
        &self,
        destination: &CollectionDestination,
    ) -> Result<CollectionDestination> {
        self.with(|tx| tx.reserve_collection(destination))
    }
    pub fn add_history(&self, job: &Job, status: &str, message: &str) -> Result<()> {
        self.with(|tx| tx.add_history(job, status, message))
    }
    pub fn history(&self, limit: usize) -> Result<Vec<HistoryEntry>> {
        self.with(|tx| tx.history(limit))
    }
    pub fn upsert_track(&self, track: &LibraryTrack) -> Result<LibraryTrack> {
        self.with(|tx| tx.upsert_track(track))
    }
    pub fn track(&self, id: &str) -> Result<Option<LibraryTrack>> {
        self.with(|tx| tx.track(id))
    }
    pub fn track_by_path(&self, path: &str) -> Result<Option<LibraryTrack>> {
        self.with(|tx| tx.track_by_path(path))
    }
    pub fn library(&self, query: &str) -> Result<Vec<LibraryTrack>> {
        self.with(|tx| tx.library(query))
    }
    /// The hook tracks local library writes. SQLite also reports commits from other connections.
    pub fn library_revision(&self) -> Result<(u64, i64)> {
        self.with(|tx| {
            Ok((
                self.library_writes.load(Ordering::Relaxed),
                tx.connection
                    .pragma_query_value(None, "data_version", |row| row.get(0))?,
            ))
        })
    }
    pub fn known_tuned_hash(&self, hash: &str) -> Result<bool> {
        self.with(|tx| {
            Ok(tx.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM tracks WHERE hash=? AND source_key=?)",
                params![hash, TUNED_TRACK_SOURCE_KEY],
                |row| row.get(0),
            )?)
        })
    }
    pub fn duplicates_for(&self, track: &Track) -> Result<Vec<LibraryTrack>> {
        self.with(|tx| tx.duplicates_for(track))
    }
    pub fn duplicate_groups(&self) -> Result<Vec<Vec<LibraryTrack>>> {
        self.with(|tx| tx.duplicate_groups())
    }
    pub fn update_track_path(&self, id: &str, file: &str) -> Result<()> {
        self.with(|tx| tx.update_track_path(id, file))
    }
    pub fn remove_track(&self, id: &str) -> Result<()> {
        self.with(|tx| tx.remove_track(id))
    }
    pub fn create_playlist(&self, name: &str) -> Result<LocalPlaylist> {
        self.with(|tx| tx.create_playlist(name))
    }
    pub fn playlists(&self) -> Result<Vec<LocalPlaylist>> {
        self.with(|tx| tx.playlists())
    }
    pub fn playlist_counts(&self) -> Result<Vec<(LocalPlaylist, i64)>> {
        self.with(|tx| all(tx.connection,
            "SELECT id,name,created_at,(SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id=p.id) FROM playlists p ORDER BY created_at,id",
            [],
            |row| Ok((to_playlist(row)?, row.get(3)?)),
        ))
    }
    pub fn rename_playlist(&self, id: &str, name: &str) -> Result<()> {
        self.with(|tx| tx.rename_playlist(id, name))
    }
    pub fn delete_playlist(&self, id: &str) -> Result<()> {
        self.with(|tx| tx.delete_playlist(id))
    }
    pub fn playlist_tracks(&self, id: &str) -> Result<Vec<LibraryTrack>> {
        self.with(|tx| tx.playlist_tracks(id))
    }
    pub fn set_playlist_tracks(&self, id: &str, ids: &[String]) -> Result<()> {
        self.with(|tx| tx.set_playlist_tracks(id, ids))
    }
    pub fn create_download_playlist(
        &self,
        name: &str,
        tracks: &[Track],
        output_path: &str,
        format: &str,
        destination: Option<&CollectionDestination>,
    ) -> Result<DownloadPlaylist> {
        self.with(|tx| tx.create_download_playlist(name, tracks, output_path, format, destination))
    }
    pub fn download_playlists(&self) -> Result<Vec<DownloadPlaylist>> {
        self.with(|tx| tx.download_playlists())
    }
    pub fn pending_download_playlists(&self) -> Result<Vec<DownloadPlaylist>> {
        self.with(|tx| {
            all(
                tx.connection,
                "SELECT * FROM download_playlists WHERE status='pending' ORDER BY rowid",
                [],
                to_download_playlist,
            )
        })
    }
    pub fn playlist_publication(&self, id: &str) -> Result<Option<PlaylistPublication>> {
        self.with(|tx| tx.playlist_publication(id))
    }
    pub fn finish_download_playlist(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<()> {
        self.with(|tx| tx.finish_download_playlist(id, status, error))
    }
}

impl StoreTransaction<'_> {
    pub fn transaction<T>(
        &self,
        work: impl FnOnce(&StoreTransaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let nested = !self.connection.is_autocommit();
        let name = format!("musicdl_{}", SAVEPOINT_ID.fetch_add(1, Ordering::Relaxed));
        let begin = if nested {
            format!("SAVEPOINT {name}")
        } else {
            "BEGIN IMMEDIATE".into()
        };
        let rollback = if nested {
            format!("ROLLBACK TO {name}; RELEASE {name}")
        } else {
            "ROLLBACK".into()
        };
        self.connection.execute_batch(&begin)?;
        let mut guard = RollbackGuard {
            connection: self.connection,
            command: rollback,
            armed: true,
        };
        let result = work(self)?;
        self.connection.execute_batch(&if nested {
            format!("RELEASE {name}")
        } else {
            "COMMIT".into()
        })?;
        guard.armed = false;
        Ok(result)
    }

    pub fn add_job(&self, job: &Job) -> Result<()> {
        let options = job.download_options.as_ref();
        let reservation_key = options
            .and_then(|options| options.output_reservation.as_ref())
            .map_or_else(String::new, |reservation| {
                output_reservation_key(&reservation.path)
            });
        self.connection.execute("INSERT INTO jobs(id,track_key,track_json,format,status,attempts,created_at,updated_at,next_attempt_at,batch_id,destination_json,destination_key,download_options_json,reservation_key) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![job.id, job.track.key, serde_json::to_string(&job.track)?, job.format, job.status, job.attempts, job.created_at, job.updated_at, job.next_attempt_at, job.batch_id, json_option(job.destination.as_ref())?, destination_key(job.destination.as_ref(), options.and_then(|options| options.output_root.as_deref()))?, json_option(options)?, reservation_key])?;
        Ok(())
    }
    pub fn set_collection_manifest_pending(
        &self,
        destination: &CollectionDestination,
        pending: bool,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE collection_destinations SET manifest_pending=? WHERE collection_key=? AND root=?",
            params![pending, destination.key, destination.root],
        )?;
        Ok(())
    }
    pub fn save_collection_skip_run(
        &self,
        destination: &CollectionDestination,
        selection: &[DownloadSelection],
    ) -> Result<()> {
        let job_ids: Vec<&str> = selection
            .iter()
            .filter_map(|item| match &item.source {
                DownloadSource::Job { id, .. } => Some(id.as_str()),
                DownloadSource::File { .. } => None,
            })
            .collect();
        self.connection.execute(
            "INSERT INTO collection_skip_runs(collection_key,root,job_ids_json,duplicates_json,selection_json)
             VALUES(?,?,?,'[]',?) ON CONFLICT(collection_key,root)
             DO UPDATE SET job_ids_json=excluded.job_ids_json, duplicates_json=excluded.duplicates_json,
                           selection_json=excluded.selection_json, report_pending=1",
            params![destination.key, destination.root, serde_json::to_string(&job_ids)?, serde_json::to_string(selection)?],
        )?;
        Ok(())
    }
    pub fn collection_skip_run<T: DeserializeOwned>(
        &self,
        destination: &CollectionDestination,
        linked_job: Option<&str>,
    ) -> Result<Option<(T, Option<Vec<DownloadSelection>>)>> {
        one(
            self.connection,
            "SELECT duplicates_json, selection_json FROM collection_skip_runs
             WHERE collection_key=?1 AND root=?2 AND report_pending=1
               AND (?3 IS NULL OR EXISTS (SELECT 1 FROM json_each(job_ids_json) WHERE value=?3))
               AND NOT EXISTS (
                   SELECT 1 FROM json_each(job_ids_json) member JOIN jobs j ON j.id=member.value
                   WHERE j.status IN ('queued','downloading','processing','retrying')
               )",
            params![destination.key, destination.root, linked_job],
            |row| {
                Ok((
                    from_json(row, "duplicates_json")?,
                    optional_json(row, "selection_json")?,
                ))
            },
        )
    }
    pub fn collection_skips(&self, destination: &CollectionDestination) -> Result<Vec<Job>> {
        all(
            self.connection,
            "SELECT j.* FROM collection_skip_runs run, json_each(run.job_ids_json) member
             JOIN jobs j ON j.id=member.value
             WHERE run.collection_key=? AND run.root=? AND j.status='skipped' ORDER BY member.key",
            params![destination.key, destination.root],
            to_job,
        )
    }
    pub fn mark_skip_report_pending(
        &self,
        destination: &CollectionDestination,
        id: &str,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE collection_skip_runs SET report_pending=1
             WHERE collection_key=? AND root=? AND EXISTS (
                 SELECT 1 FROM json_each(job_ids_json) WHERE value=?
             )",
            params![destination.key, destination.root, id],
        )?;
        Ok(())
    }
    pub fn skip_report_publication<T: DeserializeOwned>(
        &self,
        destination: &CollectionDestination,
    ) -> Result<Option<T>> {
        Ok(one(
            self.connection,
            "SELECT report_publication_json FROM collection_skip_runs WHERE collection_key=? AND root=?",
            params![destination.key, destination.root],
            |row| optional_json(row, "report_publication_json"),
        )?.flatten())
    }
    pub fn save_skip_report_publication(
        &self,
        destination: &CollectionDestination,
        publication: &impl Serialize,
        published: bool,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE collection_skip_runs SET report_publication_json=?, report_pending=?
             WHERE collection_key=? AND root=?",
            params![
                serde_json::to_string(publication)?,
                !published,
                destination.key,
                destination.root
            ],
        )?;
        Ok(())
    }
    pub fn job(&self, id: &str) -> Result<Option<Job>> {
        one(
            self.connection,
            "SELECT * FROM jobs WHERE id=?",
            [id],
            to_job,
        )
    }
    pub fn jobs(&self) -> Result<Vec<Job>> {
        all(
            self.connection,
            "SELECT * FROM jobs ORDER BY created_at,rowid",
            [],
            to_job,
        )
    }
    pub fn completed_job_at(&self, path: &str, format: &str) -> Result<Option<Job>> {
        one(
            self.connection,
            "SELECT * FROM jobs WHERE status='completed' AND output_path=? AND format=? ORDER BY rowid DESC LIMIT 1",
            params![path, format],
            to_job,
        )
    }
    pub fn has_original_output(&self, path: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE status='completed' AND format='original' AND output_path=?)",
            [path],
            |row| row.get(0),
        )?)
    }
    pub fn collection_download_results(
        &self,
        destination: &CollectionDestination,
    ) -> Result<Vec<Job>> {
        all(
            self.connection,
            "SELECT * FROM jobs WHERE destination_key=? AND status IN ('completed','skipped') ORDER BY rowid",
            [destination_key(Some(destination), None)?],
            to_job,
        )
    }
    pub fn update_job(&self, id: &str, patch: &JobPatch) -> Result<()> {
        let mut columns = Vec::new();
        let mut values = Vec::new();
        patch_sql(&mut columns, &mut values, "status", &patch.status, |v| {
            Ok(v.clone().into())
        })?;
        patch_sql(
            &mut columns,
            &mut values,
            "attempts",
            &patch.attempts,
            |v| Ok(i64::from(*v).into()),
        )?;
        patch_sql(
            &mut columns,
            &mut values,
            "next_attempt_at",
            &patch.next_attempt_at,
            |v| Ok((*v).into()),
        )?;
        patch_sql(&mut columns, &mut values, "error", &patch.error, |v| {
            Ok(v.clone().into())
        })?;
        patch_sql(
            &mut columns,
            &mut values,
            "output_path",
            &patch.output_path,
            |v| Ok(v.clone().into()),
        )?;
        patch_sql(
            &mut columns,
            &mut values,
            "file_hash",
            &patch.file_hash,
            |v| Ok(v.clone().into()),
        )?;
        patch_sql(
            &mut columns,
            &mut values,
            "progress_json",
            &patch.progress,
            json_sql,
        )?;
        patch_sql(
            &mut columns,
            &mut values,
            "track_json",
            &patch.track,
            json_sql,
        )?;
        patch_sql(
            &mut columns,
            &mut values,
            "audio_info_json",
            &patch.audio_info,
            json_sql,
        )?;
        if columns.is_empty() {
            return Ok(());
        }
        values.push(now_ms().into());
        values.push(id.to_string().into());
        self.connection.execute(
            &format!(
                "UPDATE jobs SET {},updated_at=? WHERE id=?",
                columns.join(",")
            ),
            rusqlite::params_from_iter(values),
        )?;
        Ok(())
    }
    pub fn active_duplicate(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
    ) -> Result<Option<Job>> {
        self.active_duplicate_at(track, format, destination, None)
    }
    pub fn active_duplicate_at(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
        output_root: Option<&str>,
    ) -> Result<Option<Job>> {
        self.find_active_duplicate(track, format, destination, output_root, false)
    }

    pub fn active_unreserved_duplicate_at(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
        output_root: Option<&str>,
    ) -> Result<Option<Job>> {
        self.find_active_duplicate(track, format, destination, output_root, true)
    }

    pub fn active_duplicates_at(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
        output_root: Option<&str>,
    ) -> Result<Vec<Job>> {
        self.find_active_duplicates(track, format, destination, output_root, false, -1)
    }

    pub fn active_output_at(&self, path: &str) -> Result<Option<Job>> {
        one(
            self.connection,
            "SELECT * FROM jobs WHERE reservation_key=? AND status IN ('queued','downloading','processing','retrying')",
            [output_reservation_key(path)],
            to_job,
        )
    }

    fn find_active_duplicate(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
        output_root: Option<&str>,
        unreserved_only: bool,
    ) -> Result<Option<Job>> {
        Ok(self
            .find_active_duplicates(track, format, destination, output_root, unreserved_only, 1)?
            .pop())
    }

    fn find_active_duplicates(
        &self,
        track: &Track,
        format: &str,
        destination: Option<&CollectionDestination>,
        output_root: Option<&str>,
        unreserved_only: bool,
        limit: i64,
    ) -> Result<Vec<Job>> {
        let isrc = track
            .isrc
            .as_deref()
            .map(|s| s.trim_matches(js_space))
            .filter(|s| !s.is_empty());
        let key = destination_key(destination, output_root)?;
        all(
            self.connection,
            "SELECT * FROM jobs WHERE (track_key=? OR (? IS NOT NULL AND UPPER(json_extract(track_json,'$.isrc'))=UPPER(?)) OR (? IS NOT NULL AND UPPER(json_extract(track_json,'$.isrc'))=UPPER(?))) AND format=? AND (? IS NULL OR destination_key=?) AND status IN ('queued','downloading','processing','retrying') AND (?=0 OR reservation_key='') ORDER BY rowid LIMIT ?",
            params![
                track.key,
                isrc,
                isrc,
                track.isrc.as_deref().filter(|value| !value.is_empty()),
                track.isrc,
                format,
                (destination.is_some() || output_root.is_some()).then_some(&key),
                key,
                unreserved_only,
                limit,
            ],
            to_job,
        )
    }
    pub fn collection_destination(
        &self,
        key: &str,
        root: &str,
    ) -> Result<Option<CollectionDestination>> {
        one(
            self.connection,
            "SELECT destination_json FROM collection_destinations WHERE collection_key=? AND root=?",
            params![key, root],
            |row| from_json(row, "destination_json"),
        )
    }
    pub fn reserve_collection(
        &self,
        destination: &CollectionDestination,
    ) -> Result<CollectionDestination> {
        let path_key = destination
            .directory
            .nfc()
            .collect::<String>()
            .to_lowercase();
        self.connection.execute("INSERT INTO collection_destinations(collection_key,root,destination_json,path_key) VALUES(?,?,?,?) ON CONFLICT(collection_key,root) DO NOTHING",
            params![destination.key, destination.root, serde_json::to_string(destination)?, path_key])?;
        self.collection_destination(&destination.key, &destination.root)?
            .ok_or_else(|| {
                Error::new(
                    "STORE",
                    "The collection reservation is missing after insertion.",
                )
            })
    }
    pub fn add_history(&self, job: &Job, status: &str, message: &str) -> Result<()> {
        self.record_history(&job.id, &job.track.title, status, message)
    }
    pub fn add_playlist_warning(&self, batch: &DownloadPlaylist, message: &str) -> Result<()> {
        self.record_history(&batch.id, &batch.name, "playlist-warning", message)
    }
    fn record_history(&self, id: &str, title: &str, status: &str, message: &str) -> Result<()> {
        self.connection.execute(
            "INSERT INTO history(job_id,title,status,message,created_at) VALUES(?,?,?,?,?)",
            params![id, title, status, message, now_ms()],
        )?;
        Ok(())
    }
    pub fn history(&self, limit: usize) -> Result<Vec<HistoryEntry>> {
        let limit =
            i64::try_from(limit).map_err(|_| Error::new("RANGE", "History limit is too large."))?;
        all(
            self.connection,
            "SELECT * FROM history ORDER BY id DESC LIMIT ?",
            [limit],
            |r| {
                Ok(HistoryEntry {
                    id: r.get("id")?,
                    job_id: r.get("job_id")?,
                    title: r.get("title")?,
                    status: r.get("status")?,
                    message: r.get("message")?,
                    created_at: r.get("created_at")?,
                })
            },
        )
    }
    pub fn upsert_track(&self, track: &LibraryTrack) -> Result<LibraryTrack> {
        let size = i64::try_from(track.size)
            .map_err(|_| Error::new("RANGE", "Track file size is too large for SQLite."))?;
        let mut updated = track.clone();
        updated.id = self
            .track_by_path(&track.path)?
            .map_or_else(|| track.id.clone(), |existing| existing.id);
        self.connection.execute("INSERT INTO tracks(id,path,title,artist,album,duration,codec,bitrate,size,mtime,source_key,isrc,hash) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(path) DO UPDATE SET title=excluded.title,artist=excluded.artist,album=excluded.album,duration=excluded.duration,codec=excluded.codec,bitrate=excluded.bitrate,size=excluded.size,mtime=excluded.mtime,source_key=COALESCE(excluded.source_key,tracks.source_key),isrc=COALESCE(excluded.isrc,tracks.isrc),hash=excluded.hash",
            params![updated.id, track.path, track.title, track.artist, track.album, track.duration, track.codec, track.bitrate, size, track.mtime, track.source_key, track.isrc, track.hash])?;
        Ok(updated)
    }
    pub fn track(&self, id: &str) -> Result<Option<LibraryTrack>> {
        one(
            self.connection,
            "SELECT * FROM tracks WHERE id=?",
            [id],
            to_track,
        )
    }
    pub fn track_by_path(&self, file: &str) -> Result<Option<LibraryTrack>> {
        one(
            self.connection,
            "SELECT * FROM tracks WHERE path=?",
            [file],
            to_track,
        )
    }
    pub fn library(&self, query: &str) -> Result<Vec<LibraryTrack>> {
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        all(
            self.connection,
            "SELECT * FROM tracks WHERE title LIKE ? ESCAPE '\\' OR artist LIKE ? ESCAPE '\\' OR album LIKE ? ESCAPE '\\' ORDER BY artist,album,title",
            params![pattern, pattern, pattern],
            to_track,
        )
    }
    pub fn duplicates_for(&self, track: &Track) -> Result<Vec<LibraryTrack>> {
        let isrc = track
            .isrc
            .as_deref()
            .map(|s| s.trim_matches(js_space))
            .filter(|s| !s.is_empty());
        all(
            self.connection,
            "SELECT * FROM tracks WHERE source_key IS NOT ?3
             AND (source_key=?1 OR (?2 IS NOT NULL AND UPPER(isrc)=UPPER(?2)))",
            params![track.key, isrc, TUNED_TRACK_SOURCE_KEY],
            to_track,
        )
    }
    pub fn duplicate_groups(&self) -> Result<Vec<Vec<LibraryTrack>>> {
        let hashes = all(
            self.connection,
            "SELECT hash FROM tracks WHERE hash IS NOT NULL GROUP BY hash HAVING COUNT(*)>1",
            [],
            |r| Ok(r.get::<_, String>("hash")?),
        )?;
        hashes
            .iter()
            .map(|hash| {
                all(
                    self.connection,
                    "SELECT * FROM tracks WHERE hash=? ORDER BY path",
                    [hash],
                    to_track,
                )
            })
            .collect()
    }
    pub fn update_track_path(&self, id: &str, file: &str) -> Result<()> {
        self.connection
            .execute("UPDATE tracks SET path=? WHERE id=?", params![file, id])?;
        Ok(())
    }
    pub fn remove_track(&self, id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM tracks WHERE id=?", [id])?;
        Ok(())
    }
    pub fn create_playlist(&self, name: &str) -> Result<LocalPlaylist> {
        let playlist = LocalPlaylist {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            created_at: now_ms(),
        };
        self.connection.execute(
            "INSERT INTO playlists VALUES(?,?,?)",
            params![playlist.id, playlist.name, playlist.created_at],
        )?;
        Ok(playlist)
    }
    pub fn playlists(&self) -> Result<Vec<LocalPlaylist>> {
        all(
            self.connection,
            "SELECT * FROM playlists ORDER BY created_at,id",
            [],
            to_playlist,
        )
    }
    pub fn rename_playlist(&self, id: &str, name: &str) -> Result<()> {
        self.connection
            .execute("UPDATE playlists SET name=? WHERE id=?", params![name, id])?;
        Ok(())
    }
    pub fn delete_playlist(&self, id: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM playlists WHERE id=?", [id])?;
        Ok(())
    }
    pub fn playlist_exists(&self, id: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id=?)",
            [id],
            |row| row.get(0),
        )?)
    }
    pub fn playlist_tracks(&self, id: &str) -> Result<Vec<LibraryTrack>> {
        all(
            self.connection,
            "SELECT t.* FROM playlist_tracks p JOIN tracks t ON p.track_id=t.id WHERE p.playlist_id=? ORDER BY p.position",
            [id],
            to_track,
        )
    }
    pub fn set_playlist_tracks(&self, id: &str, ids: &[String]) -> Result<()> {
        self.transaction(|tx| {
            tx.connection
                .execute("DELETE FROM playlist_tracks WHERE playlist_id=?", [id])?;
            let mut seen = HashSet::new();
            let mut position = 0_i64;
            let mut statement = tx
                .connection
                .prepare("INSERT INTO playlist_tracks VALUES(?,?,?)")?;
            for track_id in ids {
                if seen.insert(track_id) {
                    statement.execute(params![id, track_id, position])?;
                    position += 1;
                }
            }
            Ok(())
        })
    }
    pub fn create_download_playlist(
        &self,
        name: &str,
        tracks: &[Track],
        output_path: &str,
        format: &str,
        destination: Option<&CollectionDestination>,
    ) -> Result<DownloadPlaylist> {
        self.create_download_playlist_at(name, tracks, output_path, format, destination, None)
    }

    pub fn create_download_playlist_at(
        &self,
        name: &str,
        tracks: &[Track],
        output_path: &str,
        format: &str,
        destination: Option<&CollectionDestination>,
        output_root: Option<&str>,
    ) -> Result<DownloadPlaylist> {
        self.transaction(|tx| {
            let playlist = tx.create_playlist(name)?;
            let batch = DownloadPlaylist { id: Uuid::new_v4().to_string(), name: name.into(), tracks: tracks.to_vec(), playlist_id: playlist.id, output_path: output_path.into(), status: "pending".into(), format: format.into(), error: None, destination: destination.cloned(), output_root: output_root.map(str::to_owned), selection: None };
            tx.connection.execute("INSERT INTO download_playlists(id,name,tracks_json,playlist_id,output_path,status,error,format,destination_json,output_root) VALUES(?,?,?,?,?,?,NULL,?,?,?)", params![batch.id,name,serde_json::to_string(tracks)?,batch.playlist_id,output_path,"pending",format,json_option(destination)?,output_root])?;
            Ok(batch)
        })
    }
    pub fn set_download_playlist_selection(
        &self,
        id: &str,
        selection: &[DownloadSelection],
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE download_playlists SET selection_json=? WHERE id=?",
            params![serde_json::to_string(selection)?, id],
        )?;
        Ok(())
    }
    pub fn download_playlists(&self) -> Result<Vec<DownloadPlaylist>> {
        all(
            self.connection,
            "SELECT * FROM download_playlists",
            [],
            to_download_playlist,
        )
    }
    pub fn download_playlist_pending(&self, id: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM download_playlists WHERE id=? AND status='pending')",
            [id],
            |row| row.get(0),
        )?)
    }
    pub fn playlist_publication(&self, id: &str) -> Result<Option<PlaylistPublication>> {
        one(
            self.connection,
            "SELECT publication_json FROM download_playlist_publications WHERE batch_id=?",
            [id],
            |row| from_json(row, "publication_json"),
        )
    }
    pub fn record_playlist_publication(
        &self,
        id: &str,
        publication: &PlaylistPublication,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO download_playlist_publications (batch_id,publication_json) VALUES (?,?)",
            params![id, serde_json::to_string(publication)?],
        )?;
        Ok(())
    }
    pub fn finish_download_playlist(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<()> {
        self.transaction(|tx| {
            let changed = tx.connection.execute(
                "UPDATE download_playlists SET status=?,error=? WHERE id=?",
                params![status, error, id],
            )?;
            if changed != 0 {
                tx.connection.execute(
                    "DELETE FROM download_playlist_publications WHERE batch_id=?",
                    [id],
                )?;
            }
            Ok(())
        })
    }
}

fn all<T>(
    connection: &Connection,
    sql: &str,
    params: impl Params,
    read: impl Fn(&Row<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    let mut statement = connection.prepare(sql)?;
    let mut rows = statement.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(read(row)?);
    }
    Ok(out)
}
fn one<T>(
    connection: &Connection,
    sql: &str,
    params: impl Params,
    read: impl Fn(&Row<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let mut statement = connection.prepare(sql)?;
    let mut rows = statement.query(params)?;
    rows.next()?.map(read).transpose()
}
fn columns(connection: &Connection, table: &str) -> Result<HashSet<String>> {
    Ok(all(
        connection,
        &format!("PRAGMA table_info({table})"),
        [],
        |r| Ok(r.get::<_, String>("name")?),
    )?
    .into_iter()
    .collect())
}
fn from_json<T: DeserializeOwned>(row: &Row<'_>, column: &str) -> Result<T> {
    Ok(serde_json::from_str(&row.get::<_, String>(column)?)?)
}
fn optional_text(row: &Row<'_>, column: &str) -> Result<Option<String>> {
    Ok(row
        .get::<_, Option<String>>(column)?
        .filter(|s| !s.is_empty()))
}
fn optional_json<T: DeserializeOwned>(row: &Row<'_>, column: &str) -> Result<Option<T>> {
    optional_text(row, column)?
        .map(|text| serde_json::from_str(&text).map_err(Into::into))
        .transpose()
}
fn json_option<T: Serialize>(value: Option<&T>) -> Result<Option<String>> {
    value
        .map(|v| serde_json::to_string(v).map_err(Into::into))
        .transpose()
}
fn json_sql<T: Serialize>(value: &T) -> Result<SqlValue> {
    Ok(serde_json::to_string(value)?.into())
}
fn output_reservation_key(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

fn destination_key(
    destination: Option<&CollectionDestination>,
    output_root: Option<&str>,
) -> Result<String> {
    if let Some(destination) = destination {
        return Ok(serde_json::to_string(&[
            &destination.root,
            &destination.key,
        ])?);
    }
    Ok(output_root
        .map(|root| serde_json::to_string(&["output-root", root]))
        .transpose()?
        .unwrap_or_default())
}
fn patch_sql<T>(
    columns: &mut Vec<String>,
    values: &mut Vec<SqlValue>,
    name: &str,
    patch: &Patch<T>,
    convert: impl FnOnce(&T) -> Result<SqlValue>,
) -> Result<()> {
    let value = match patch {
        Patch::Unchanged => return Ok(()),
        Patch::Null => SqlValue::Null,
        Patch::Value(value) => convert(value)?,
    };
    columns.push(format!("{name}=?"));
    values.push(value);
    Ok(())
}
fn to_playlist(row: &Row<'_>) -> Result<LocalPlaylist> {
    Ok(LocalPlaylist {
        id: row.get("id")?,
        name: row.get("name")?,
        created_at: row.get("created_at")?,
    })
}
fn to_download_playlist(row: &Row<'_>) -> Result<DownloadPlaylist> {
    Ok(DownloadPlaylist {
        id: row.get("id")?,
        name: row.get("name")?,
        tracks: from_json(row, "tracks_json")?,
        playlist_id: row.get("playlist_id")?,
        output_path: row.get("output_path")?,
        status: row.get("status")?,
        format: row.get("format")?,
        error: optional_text(row, "error")?,
        destination: optional_json(row, "destination_json")?,
        output_root: optional_text(row, "output_root")?,
        selection: optional_json(row, "selection_json")?,
    })
}
fn to_job(r: &Row<'_>) -> Result<Job> {
    Ok(Job {
        id: r.get("id")?,
        track: from_json(r, "track_json")?,
        format: r.get("format")?,
        status: r.get("status")?,
        attempts: r.get("attempts")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        next_attempt_at: r.get("next_attempt_at")?,
        error: optional_text(r, "error")?,
        output_path: optional_text(r, "output_path")?,
        file_hash: optional_text(r, "file_hash")?,
        batch_id: optional_text(r, "batch_id")?,
        progress: optional_json(r, "progress_json")?,
        audio_info: optional_json(r, "audio_info_json")?,
        destination: optional_json(r, "destination_json")?,
        download_options: optional_json(r, "download_options_json")?,
    })
}
fn to_track(r: &Row<'_>) -> Result<LibraryTrack> {
    Ok(LibraryTrack {
        id: r.get("id")?,
        path: r.get("path")?,
        title: r.get("title")?,
        artist: r.get("artist")?,
        album: r.get("album")?,
        duration: r.get("duration")?,
        codec: r.get("codec")?,
        bitrate: r.get("bitrate")?,
        size: u64::try_from(r.get::<_, i64>("size")?)
            .map_err(|_| Error::new("RANGE", "Stored track file size is negative."))?,
        mtime: r.get("mtime")?,
        source_key: optional_text(r, "source_key")?,
        isrc: optional_text(r, "isrc")?,
        hash: optional_text(r, "hash")?,
    })
}
pub fn now_ms() -> i64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
struct ActiveGuard(usize);
impl ActiveGuard {
    fn new(id: usize) -> Self {
        ACTIVE.with(|a| {
            a.borrow_mut().insert(id);
        });
        Self(id)
    }
}
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.with(|a| {
            a.borrow_mut().remove(&self.0);
        });
    }
}
struct RollbackGuard<'a> {
    connection: &'a Connection,
    command: String,
    armed: bool,
}
impl Drop for RollbackGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.connection.execute_batch(&self.command);
        }
    }
}
