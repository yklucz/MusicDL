use crate::manager::{compatible_audio, indexed_file_is_current, same_recording};
use musicdl_core::{
    error::{Error, Result},
    safety::{contained, ensure_safe_parent, exists, hash_file, redact},
    store::{Store, StoreTransaction},
    types::{
        DownloadPlaylist, DownloadSelection, DownloadSource, Job, LibraryTrack, PlaylistAudio,
        PlaylistPublication,
    },
};
use musicdl_library::{mtime_ms, playlists::render_m3u};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const OCCUPIED: &str = "A file already occupies the local playlist path.";
const DELETED: &str = "The local playlist was deleted before export.";
const AUDIO_VERIFICATION: &str = "PLAYLIST_AUDIO";

#[derive(Default)]
pub(crate) struct PlaylistPublisher {
    syncing: tokio::sync::Mutex<()>,
}

impl PlaylistPublisher {
    pub(crate) async fn sync(&self, store: &Store, downloads_dir: String) -> Result<()> {
        let _sync = self.syncing.lock().await;
        let store = store.clone();
        tokio::task::spawn_blocking(move || sync_pending(&store, &downloads_dir))
            .await
            .map_err(|error| Error::new("PLAYLIST", error.to_string()))?
    }
}

fn sync_pending(store: &Store, downloads_dir: &str) -> Result<()> {
    let batches = store.pending_download_playlists()?;
    if batches.is_empty() {
        return Ok(());
    }
    let jobs = store.pending_jobs()?;
    let mut first_error = None;
    for batch in batches {
        if let Err(mut error) = sync_batch(store, downloads_dir, &batch, &jobs) {
            error.message = redact(&format!(
                "Could not publish local playlist {}. {}",
                batch.name, error.message
            ));
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn sync_batch(
    store: &Store,
    downloads_dir: &str,
    batch: &DownloadPlaylist,
    jobs: &[Job],
) -> Result<()> {
    let publication = match store.playlist_publication(&batch.id)? {
        Some(publication) => Some(publication),
        None if has_pending_tracks(batch, jobs) => None,
        None => prepare_publication(store, batch, plan_publication(store, downloads_dir, batch))?,
    };
    if let Some(publication) = publication {
        publish_playlist(store, batch, &publication)?;
    }
    Ok(())
}

fn has_pending_tracks(batch: &DownloadPlaylist, jobs: &[Job]) -> bool {
    if let Some(selection) = &batch.selection {
        return selection.iter().any(|item| {
            matches!(&item.source, DownloadSource::Job { id, .. } if jobs.iter().any(|job| job.id == *id))
        });
    }
    jobs.iter().any(|job| {
        job.format == batch.format
            && batch.destination.as_ref().map_or_else(
                || {
                    batch.output_root.as_ref().is_none_or(|root| {
                        job.download_options
                            .as_ref()
                            .and_then(|options| options.output_root.as_ref())
                            == Some(root)
                    })
                },
                |target| {
                    job.destination
                        .as_ref()
                        .is_some_and(|destination| destination.directory == target.directory)
                },
            )
            && batch
                .tracks
                .iter()
                .any(|track| same_recording(&job.track, track))
    })
}

fn plan_publication(
    store: &Store,
    downloads_dir: &str,
    batch: &DownloadPlaylist,
) -> Result<PlaylistPublication> {
    let tracks = if let Some(selection) = &batch.selection {
        let mut tracks = Vec::with_capacity(selection.len());
        for item in selection {
            if let Some(track) = resolve_selection(store, &batch.format, item)? {
                tracks.push(track);
            }
        }
        tracks
    } else {
        // Batches created by older versions carry recordings but no chosen job or file.
        let mut tracks = Vec::new();
        for source in &batch.tracks {
            let mut missing = None;
            for track in store.duplicates_for(source)? {
                if compatible_audio(&track, source, &batch.format, |path| {
                    store.has_original_output(path)
                })? && batch.destination.as_ref().map_or_else(
                    || {
                        batch
                            .output_root
                            .as_ref()
                            .is_none_or(|root| contained(root, &track.path))
                    },
                    |target| Path::new(&track.path).parent() == Some(Path::new(&target.directory)),
                ) {
                    if indexed_file_is_current(&track)? {
                        let sha256 = hash_file(&track.path)?;
                        tracks.push((track, sha256));
                        missing = None;
                        break;
                    }
                    if store
                        .completed_job_at(&track.path, &batch.format)?
                        .is_some()
                    {
                        missing.get_or_insert(track.path);
                    }
                }
            }
            if let Some(path) = missing {
                return Err(Error::new(AUDIO_VERIFICATION, audio_changed(&path)));
            }
        }
        tracks
    };
    let root = batch
        .destination
        .as_ref()
        .map(|destination| destination.root.as_str())
        .or(batch.output_root.as_deref())
        .unwrap_or(downloads_dir);
    let warning = (tracks.len() < batch.tracks.len()).then(|| {
        format!(
            "{}/{} tracks downloaded; unavailable or failed tracks omitted.",
            tracks.len(),
            batch.tracks.len()
        )
    });
    let (tracks, hashes): (Vec<_>, Vec<_>) = tracks.into_iter().unzip();
    let audio = tracks
        .iter()
        .zip(hashes)
        .map(|(track, sha256)| PlaylistAudio {
            path: track.path.clone(),
            sha256,
        })
        .collect();
    Ok(PlaylistPublication {
        root: root.into(),
        contents: render_m3u(&tracks, parent(Path::new(&batch.output_path))?, true)?,
        track_ids: tracks.into_iter().map(|track| track.id).collect(),
        warning,
        audio: Some(audio),
    })
}

fn resolve_selection(
    store: &Store,
    format: &str,
    item: &DownloadSelection,
) -> Result<Option<(LibraryTrack, String)>> {
    let job = match &item.source {
        DownloadSource::Job { id, .. } => store.job(id)?.filter(|job| job.status == "completed"),
        DownloadSource::File { .. } => None,
    };
    let (path, expected_hash) = match &item.source {
        DownloadSource::Job { .. } => {
            let Some(job) = &job else {
                return Ok(None);
            };
            let path = job.output_path.as_deref().ok_or_else(|| {
                Error::new(
                    AUDIO_VERIFICATION,
                    format!(
                        "No saved audio path for {}. Export the playlist again.",
                        item.track.title
                    ),
                )
            })?;
            let hash = job
                .file_hash
                .as_deref()
                .ok_or_else(|| Error::new(AUDIO_VERIFICATION, audio_changed(path)))?;
            (path, hash)
        }
        DownloadSource::File {
            path,
            sha256: Some(hash),
        } => (path.as_str(), hash.as_str()),
        DownloadSource::File { path, sha256: None } => {
            return Err(Error::new(AUDIO_VERIFICATION, audio_changed(path)));
        }
    };
    let metadata = verified_audio(path, expected_hash)
        .ok_or_else(|| Error::new(AUDIO_VERIFICATION, audio_changed(path)))?;
    if let Some(indexed) = store.track_by_path(path)? {
        return Ok(Some((indexed, expected_hash.into())));
    }
    // A chosen file can be verified by its hash even after its index row was removed.
    let completed = if job.is_none() {
        store.completed_job_at(path, format)?
    } else {
        None
    };
    let info = job
        .as_ref()
        .or(completed.as_ref())
        .filter(|job| job.file_hash.as_deref() == Some(expected_hash))
        .and_then(|job| job.audio_info.as_ref());
    let track = LibraryTrack {
        id: Uuid::new_v4().to_string(),
        path: path.into(),
        title: item.track.title.clone(),
        artist: item
            .track
            .artist
            .as_deref()
            .unwrap_or("Unknown Artist")
            .into(),
        album: item.track.album.clone().unwrap_or_default(),
        duration: info.map_or(item.track.duration.unwrap_or(0.0), |info| info.duration),
        codec: info.map_or_else(|| "unknown".into(), |info| info.codec.clone()),
        bitrate: info.map_or(0.0, |info| info.bitrate),
        size: metadata.len(),
        mtime: mtime_ms(&metadata)?,
        source_key: Some(item.track.key.clone()),
        isrc: item.track.isrc.clone(),
        hash: Some(expected_hash.into()),
    };
    let indexed = store.transaction(|tx| {
        if let Some(indexed) = tx.track_by_path(path)? {
            Ok(indexed)
        } else {
            tx.upsert_track(&track)
        }
    })?;
    Ok(Some((indexed, expected_hash.into())))
}

fn prepare_publication(
    store: &Store,
    batch: &DownloadPlaylist,
    draft: Result<PlaylistPublication>,
) -> Result<Option<PlaylistPublication>> {
    store.transaction(|tx| {
        if !tx.download_playlist_pending(&batch.id)? {
            return Ok(None);
        }
        if let Some(publication) = tx.playlist_publication(&batch.id)? {
            return Ok(Some(publication));
        }
        if !tx.playlist_exists(&batch.playlist_id)? {
            tx.finish_download_playlist(&batch.id, "failed", Some(DELETED))?;
            return Ok(None);
        }
        // A retry may have been queued while gathering the chosen audio files.
        if let Some(selection) = &batch.selection {
            for item in selection {
                if let DownloadSource::Job { id, .. } = &item.source
                    && tx.job(id)?.is_some_and(|job| {
                        matches!(
                            job.status.as_str(),
                            "queued" | "retrying" | "downloading" | "processing"
                        )
                    })
                {
                    return Ok(None);
                }
            }
        } else {
            for track in &batch.tracks {
                if tx
                    .active_duplicate_at(
                        track,
                        &batch.format,
                        batch.destination.as_ref(),
                        batch.output_root.as_deref(),
                    )?
                    .is_some()
                {
                    return Ok(None);
                }
            }
        }
        let draft = draft.and_then(|draft| {
            ensure_safe_parent(&draft.root, &batch.output_path)?;
            Ok(draft)
        });
        let draft = match draft {
            Ok(draft) => draft,
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "ERR_SQLITE_ERROR" | "STORE" | "STORE_CLOSED"
                ) =>
            {
                return Err(error);
            }
            Err(error) => {
                let message = redact(&error.message);
                if error.code == AUDIO_VERIFICATION {
                    fail_audio_verification(tx, batch, &message)?;
                } else {
                    tx.finish_download_playlist(&batch.id, "failed", Some(&message))?;
                }
                return Ok(None);
            }
        };
        if exists(&batch.output_path)? {
            tx.finish_download_playlist(&batch.id, "failed", Some(OCCUPIED))?;
            return Ok(None);
        }
        tx.record_playlist_publication(&batch.id, &draft)?;
        Ok(Some(draft))
    })
}

fn publish_playlist(
    store: &Store,
    batch: &DownloadPlaylist,
    publication: &PlaylistPublication,
) -> Result<()> {
    let output = Path::new(&batch.output_path);
    ensure_safe_parent(&publication.root, output)?;
    let contents = publication.contents.as_bytes();
    let staged = if exists(output)? {
        None
    } else {
        Some(stage(output, contents)?)
    };
    let recovered;
    let audio = match publication.audio.as_deref() {
        Some(audio) => Ok(audio),
        None => {
            recovered = recover_audio_checks(store, batch, publication)?;
            recovered.as_deref().map_err(Clone::clone)
        }
    };
    // Hash outside the SQLite write transaction so queue workers can keep making progress.
    let verified = audio.and_then(|audio| {
        let mut seen = HashSet::new();
        for check in audio {
            if seen.insert((&check.path, &check.sha256))
                && verified_audio(&check.path, &check.sha256).is_none()
            {
                return Err(audio_changed(&check.path));
            }
        }
        Ok(audio)
    });

    // The prepared journal has committed. Serialize the final file decision with
    // membership and status so independent MusicDL processes can safely recover it.
    store.transaction(|tx| {
        if !tx.download_playlist_pending(&batch.id)? {
            return Ok(());
        }
        if !tx.playlist_exists(&batch.playlist_id)? {
            return tx.finish_download_playlist(&batch.id, "failed", Some(DELETED));
        }
        let audio = match &verified {
            Ok(audio) => audio,
            Err(message) => return fail_audio_verification(tx, batch, message),
        };
        if audio.len() != publication.track_ids.len() {
            return fail_audio_verification(tx, batch, UNVERIFIED);
        }
        for (id, check) in publication.track_ids.iter().zip(*audio) {
            if tx.track(id)?.is_none_or(|track| track.path != check.path) {
                return fail_audio_verification(tx, batch, &audio_changed(&check.path));
            }
        }
        ensure_safe_parent(&publication.root, output)?;
        let matches = match matches_contents(output, contents)? {
            Some(matches) => matches,
            None => {
                let staged = staged.map_or_else(|| stage(output, contents), Ok)?;
                match staged.persist_noclobber(output) {
                    Ok(_) => true,
                    Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                        matches_contents(output, contents)? == Some(true)
                    }
                    Err(error) => return Err(error.error.into()),
                }
            }
        };
        if !matches {
            return tx.finish_download_playlist(&batch.id, "failed", Some(OCCUPIED));
        }
        tx.set_playlist_tracks(&batch.playlist_id, &publication.track_ids)?;
        tx.finish_download_playlist(&batch.id, "completed", publication.warning.as_deref())
    })
}

const UNVERIFIED: &str =
    "The saved audio references could not be verified. Export the playlist again.";

fn fail_audio_verification(
    tx: &StoreTransaction<'_>,
    batch: &DownloadPlaylist,
    message: &str,
) -> Result<()> {
    tx.finish_download_playlist(&batch.id, "failed", Some(message))?;
    tx.add_playlist_warning(batch, message)
}

fn audio_changed(path: &str) -> String {
    redact(&format!(
        "Playlist audio is missing or changed at {path}. Restore the file or export the playlist again."
    ))
}

fn verified_audio(path: &str, sha256: &str) -> Option<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)?;
    hash_file(path)
        .is_ok_and(|hash| hash == sha256)
        .then_some(metadata)
}

fn recover_audio_checks(
    store: &Store,
    batch: &DownloadPlaylist,
    publication: &PlaylistPublication,
) -> Result<std::result::Result<Vec<PlaylistAudio>, String>> {
    // Older journals have paths and track IDs, but no saved audio hashes.
    let mut receipts = HashMap::new();
    for item in batch.selection.iter().flatten() {
        match &item.source {
            DownloadSource::Job { id, .. } => {
                if let Some((path, hash)) = store
                    .job(id)?
                    .filter(|job| job.status == "completed")
                    .and_then(|job| job.output_path.zip(job.file_hash))
                {
                    receipts.insert(path, hash);
                }
            }
            DownloadSource::File {
                path,
                sha256: Some(hash),
            } => {
                receipts.insert(path.clone(), hash.clone());
            }
            DownloadSource::File { sha256: None, .. } => {}
        }
    }
    let mut tracks = Vec::new();
    let mut checks = Vec::new();
    for id in &publication.track_ids {
        let Some(track) = store.track(id)? else {
            return Ok(Err(UNVERIFIED.into()));
        };
        let Some(sha256) = receipts.get(&track.path).cloned() else {
            return Ok(Err(redact(&format!(
                "{UNVERIFIED} Audio path: {}",
                track.path
            ))));
        };
        checks.push(PlaylistAudio {
            path: track.path.clone(),
            sha256,
        });
        tracks.push(track);
    }
    let current = render_m3u(&tracks, parent(Path::new(&batch.output_path))?, true)?;
    if let Some(path) = media_paths(&publication.contents)
        .zip(media_paths(&current))
        .find_map(|(before, after)| (before != after).then_some(before))
    {
        return Ok(Err(audio_changed(path)));
    }
    if media_paths(&publication.contents).count() != media_paths(&current).count() {
        return Ok(Err(UNVERIFIED.into()));
    }
    Ok(Ok(checks))
}

fn media_paths(contents: &str) -> impl Iterator<Item = &str> {
    contents.lines().filter(|line| !line.starts_with('#'))
}

fn parent(output: &Path) -> Result<&Path> {
    output
        .parent()
        .ok_or_else(|| Error::new("UNSAFE_PATH", "Invalid playlist output path."))
}

fn stage(output: &Path, contents: &[u8]) -> Result<NamedTempFile> {
    let mut temporary = tempfile::Builder::new()
        .prefix(".musicdl-m3u8-")
        .tempfile_in(parent(output)?)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn matches_contents(output: &Path, contents: &[u8]) -> Result<Option<bool>> {
    let metadata = match fs::symlink_metadata(output) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let len = contents.len() as u64;
    if !metadata.is_file() || metadata.len() != len {
        return Ok(Some(false));
    }
    let file = match File::open(output) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut actual = Vec::with_capacity(contents.len());
    file.take(len + 1).read_to_end(&mut actual)?;
    Ok(Some(actual == contents))
}
