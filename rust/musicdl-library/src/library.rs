use crate::{
    check_cancel, copy_exclusive, mtime_ms, path_text, publish, publish_staged, trim_js,
    write_exclusive,
};
use musicdl_core::{
    error::{Error, Result},
    safety::{clean_text, ensure_safe_parent, exists, expand_path, hash_file, safe_segment},
    store::Store,
    types::{LibraryTrack, PlanEntry, TUNED_TRACK_SOURCE_KEY, Track},
};
use musicdl_media::audio::{AudioInfo, AudioProcessor, TuneOptions};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::Metadata,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub struct Library {
    pub store: Store,
    pub audio: Arc<AudioProcessor>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ImportResult {
    pub tracks: Vec<LibraryTrack>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Corrections {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

pub type ImportProgress = Arc<dyn Fn(usize, &Path) + Send + Sync>;

pub fn available_tracks(tracks: &[LibraryTrack]) -> impl Iterator<Item = &LibraryTrack> {
    tracks
        .iter()
        .filter(|track| Path::new(&track.path).is_file())
}

impl Library {
    pub fn new(store: Store, audio: Arc<AudioProcessor>) -> Self {
        Self { store, audio }
    }

    pub async fn index(&self, file: &Path, cancel: CancellationToken) -> Result<LibraryTrack> {
        check_cancel(&cancel)?;
        let absolute = expand_path(file)?;
        let metadata = tokio::fs::symlink_metadata(&absolute).await?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(Error::new(
                "UNSAFE_PATH",
                "Import a regular audio file; symlinks are skipped.",
            ));
        }
        let canonical = normal_canonical(tokio::fs::canonicalize(&absolute).await?);
        let file = path_text(&canonical);
        let existing = self.store.track_by_path(&file)?;
        let modified = mtime_ms(&metadata)?;
        if let Some(item) = &existing
            && item.size == metadata.len()
            && item.mtime == modified
        {
            return Ok(item.clone());
        }
        let info = self.audio.probe(&canonical, cancel.clone()).await?;
        check_cancel(&cancel)?;
        let hash = hash_audio(&canonical).await?;
        let tuned = info.has_tuned_marker() || self.store.known_tuned_hash(&hash)?;
        let mut indexed = index_entry(&canonical, &metadata, info, hash)?;
        if let Some(existing) = existing {
            indexed.id = existing.id;
            indexed.source_key = existing.source_key;
            indexed.isrc = indexed.isrc.or(existing.isrc);
        }
        if tuned {
            indexed.source_key = Some(TUNED_TRACK_SOURCE_KEY.into());
        }
        self.store.upsert_track(&indexed)
    }

    pub async fn import(
        &self,
        input: &Path,
        copy_to: Option<&Path>,
        cancel: CancellationToken,
        progress: Option<ImportProgress>,
    ) -> Result<ImportResult> {
        let mut output = ImportResult::default();
        let mut pending = vec![expand_path(input)?];
        let mut visited = 0;
        while let Some(file) = pending.pop() {
            check_cancel(&cancel)?;
            visited += 1;
            if visited > 100_000 {
                return Err(Error::new(
                    "IMPORT_LIMIT",
                    "Import exceeds 100,000 entries. Import smaller directories separately.",
                ));
            }
            let metadata = tokio::fs::symlink_metadata(&file).await?;
            if metadata.file_type().is_symlink() {
                output
                    .errors
                    .push(format!("Skipped symlink: {}", file.display()));
                continue;
            }
            if metadata.is_dir() {
                let mut entries = tokio::fs::read_dir(&file).await?;
                let mut children = Vec::new();
                while let Some(entry) = entries.next_entry().await? {
                    if !entry.file_name().to_string_lossy().starts_with('.') {
                        children.push(entry.path());
                    }
                }
                children.sort();
                pending.extend(children.into_iter().rev());
                continue;
            }
            if !metadata.is_file() || !audio_extension(&file) {
                continue;
            }
            let result = async {
                if let Some(root) = copy_to {
                    self.import_copy(&file, root, cancel.clone()).await
                } else {
                    let indexed = self.index(&file, cancel.clone()).await?;
                    Ok((file.clone(), indexed))
                }
            }
            .await;
            match result {
                Ok((target, indexed)) => {
                    output.tracks.push(indexed);
                    if let Some(progress) = &progress {
                        progress(output.tracks.len(), &target);
                    }
                }
                Err(error) => {
                    if error.code == "IMPORT_INDEX" && cancel.is_cancelled() {
                        return Err(error);
                    }
                    check_cancel(&cancel)?;
                    output.errors.push(format!("{}: {error}", file.display()));
                }
            }
        }
        Ok(output)
    }

    async fn import_copy(
        &self,
        source: &Path,
        root: &Path,
        cancel: CancellationToken,
    ) -> Result<(PathBuf, LibraryTrack)> {
        let root = expand_path(root)?;
        let stem = safe_segment(
            source
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or(""),
        );
        let target = root.join(format!("{stem}{}", extension(source)));
        ensure_safe_parent(&root, &target)?;
        if exists(&target)? {
            return Err(Error::new("EXISTS", "Import destination already exists."));
        }
        let staging = tempfile::Builder::new()
            .prefix(".musicdl-import-")
            .tempdir_in(&root)?;
        let staged = staging.path().join(format!("audio{}", extension(source)));
        copy_exclusive(source, &staged).await?;
        check_cancel(&cancel)?;
        let info = self.audio.probe(&staged, cancel.clone()).await?;
        let hash = hash_audio(&staged).await?;
        let tuned = info.has_tuned_marker() || self.store.known_tuned_hash(&hash)?;
        ensure_safe_parent(&root, &target)?;
        check_cancel(&cancel)?;
        publish_staged(&staged, &target).await?;

        // The file is visible. Finish indexing even if cancellation arrives now.
        let indexed = async {
            let metadata = tokio::fs::symlink_metadata(&target).await?;
            if !metadata.is_file() {
                return Err(Error::new(
                    "FILE_CHANGED",
                    "The import destination changed after publication.",
                ));
            }
            let canonical = normal_canonical(tokio::fs::canonicalize(&target).await?);
            let mut indexed = index_entry(&canonical, &metadata, info, hash)?;
            if tuned {
                indexed.source_key = Some(TUNED_TRACK_SOURCE_KEY.into());
            }
            self.store.upsert_track(&indexed)
        }
        .await
        .map_err(|error| {
            Error::new(
                "IMPORT_INDEX",
                format!(
                    "Saved {}. Could not index the copy. {error}",
                    target.display()
                ),
            )
        })?;
        Ok((target, indexed))
    }

    pub fn plan_organization(
        &self,
        tracks: &[LibraryTrack],
        root: &Path,
        structure: &str,
    ) -> Result<Vec<PlanEntry>> {
        let root = expand_path(root)?;
        let mut seen = HashSet::new();
        let mut output = Vec::new();
        for track in tracks {
            let folder = if structure == "artist-album" {
                root.join(safe_segment(&track.artist)).join(safe_segment(
                    if track.album.is_empty() {
                        "Unknown Album"
                    } else {
                        &track.album
                    },
                ))
            } else {
                root.clone()
            };
            let destination = folder.join(format!(
                "{}{}",
                safe_segment(&format!("{} - {}", track.title, track.artist)),
                extension(Path::new(&track.path))
            ));
            let destination = path_text(&destination);
            let key = if cfg!(target_os = "linux") {
                destination.clone()
            } else {
                destination.to_lowercase()
            };
            if !seen.insert(key) {
                return Err(Error::new(
                    "COLLISION",
                    "Multiple tracks would use the same filename. Correct metadata first.",
                ));
            }
            if track.path != destination {
                output.push(PlanEntry {
                    source: track.path.clone(),
                    destination,
                });
            }
        }
        Ok(output)
    }

    pub async fn organize(&self, plan: &[PlanEntry], destination_root: &Path) -> Result<()> {
        for entry in plan {
            if tokio::fs::try_exists(&entry.destination).await? {
                return Err(Error::new(
                    "EXISTS",
                    format!("Destination already exists: {}", entry.destination),
                ));
            }
            let metadata = tokio::fs::symlink_metadata(&entry.source).await?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(Error::new(
                    "UNSAFE_PATH",
                    "Source changed or contains a symlink.",
                ));
            }
        }
        for entry in plan {
            ensure_safe_parent(destination_root, Path::new(&entry.destination))?;
            let track = self.store.track_by_path(&entry.source)?;
            publish(Path::new(&entry.source), Path::new(&entry.destination)).await?;
            if let Some(track) = track {
                self.store
                    .update_track_path(&track.id, &entry.destination)?;
            }
        }
        Ok(())
    }

    pub async fn correct(
        &self,
        id: &str,
        corrections: Corrections,
        write_tags: bool,
    ) -> Result<LibraryTrack> {
        let current = self
            .store
            .track(id)?
            .ok_or_else(|| Error::new("NOT_FOUND", "Library track not found."))?;
        let mut updated = current.clone();
        for (target, value) in [
            (&mut updated.title, corrections.title),
            (&mut updated.artist, corrections.artist),
            (&mut updated.album, corrections.album),
        ] {
            if let Some(value) = value {
                *target = trim_js(&clean_text(&value)).to_owned();
            }
        }
        if updated.title.is_empty() || updated.artist.is_empty() {
            return Err(Error::new("METADATA", "Title and artist cannot be empty."));
        }
        if write_tags {
            let source = Path::new(&current.path);
            let before = tokio::fs::symlink_metadata(source).await?;
            if !before.is_file() || before.file_type().is_symlink() {
                return Err(Error::new("UNSAFE_PATH", "Unsafe source file."));
            }
            let parent = source
                .parent()
                .ok_or_else(|| Error::new("UNSAFE_PATH", "Invalid source path."))?;
            let staging = tempfile::Builder::new()
                .prefix(".musicdl-edit-")
                .tempdir_in(parent)?;
            let track = manual_track(&updated);
            let processed = self
                .audio
                .process(
                    source,
                    staging.path(),
                    "original",
                    &track,
                    CancellationToken::new(),
                    None,
                )
                .await?;
            if extension(source).trim_start_matches('.') != processed.extension {
                return Err(Error::new(
                    "FORMAT",
                    "Tag writing would change this container. Export a converted copy instead.",
                ));
            }
            let now = tokio::fs::metadata(source).await?;
            if now.len() != before.len() || mtime_ms(&now)? != mtime_ms(&before)? {
                return Err(Error::new(
                    "FILE_CHANGED",
                    "The audio file changed while editing. Try again.",
                ));
            }
            let backup = PathBuf::from(format!(
                "{}.musicdl-backup-{}",
                current.path,
                Uuid::new_v4()
            ));
            copy_exclusive(source, &backup).await?;
            tokio::fs::rename(&processed.file, source).await?;
            let after = tokio::fs::metadata(source).await?;
            updated.size = after.len();
            updated.mtime = mtime_ms(&after)?;
            updated.hash = Some(hash_file(source)?);
        }
        self.store.upsert_track(&updated)
    }

    pub async fn missing(&self) -> Result<Vec<LibraryTrack>> {
        let mut output = Vec::new();
        for track in self.store.library("")? {
            if !tokio::fs::try_exists(&track.path).await? {
                output.push(track);
            }
        }
        Ok(output)
    }

    pub async fn convert(
        &self,
        id: &str,
        format: &str,
        destination_root: &Path,
        cancel: CancellationToken,
    ) -> Result<LibraryTrack> {
        let source = self
            .store
            .track(id)?
            .ok_or_else(|| Error::new("NOT_FOUND", "Library track not found."))?;
        let root = expand_path(destination_root)?;
        tokio::fs::create_dir_all(&root).await?;
        let staging = tempfile::Builder::new()
            .prefix(".musicdl-convert-")
            .tempdir_in(&root)?;
        let track = manual_track(&source);
        let processed = self
            .audio
            .process(
                Path::new(&source.path),
                staging.path(),
                format,
                &track,
                cancel.clone(),
                None,
            )
            .await?;
        let destination = root.join(format!(
            "{}.{}",
            safe_segment(&format!("{} - {}", source.title, source.artist)),
            processed.extension
        ));
        ensure_safe_parent(&root, &destination)?;
        publish(&processed.file, &destination).await?;
        let mut indexed = self.index(&destination, cancel).await?;
        indexed.source_key = source.source_key;
        indexed.isrc = source.isrc;
        self.store.upsert_track(&indexed)
    }

    pub async fn export_tuned(
        &self,
        id: &str,
        options: &TuneOptions,
        destination_root: &Path,
        cancel: CancellationToken,
    ) -> Result<LibraryTrack> {
        check_cancel(&cancel)?;
        let source = self
            .store
            .track(id)?
            .ok_or_else(|| Error::new("NOT_FOUND", "Library track not found."))?;
        let root = expand_path(destination_root)?;
        tokio::fs::create_dir_all(&root).await?;
        let root = normal_canonical(tokio::fs::canonicalize(&root).await?);
        let staging = tempfile::Builder::new()
            .prefix(".musicdl-tune-")
            .tempdir_in(&root)?;
        let processed = self
            .audio
            .process_tuned(
                Path::new(&source.path),
                staging.path(),
                options,
                &manual_track(&source),
                cancel.clone(),
            )
            .await?;
        check_cancel(&cancel)?;
        let hash = hash_audio(&processed.file).await?;
        let stem = safe_segment(&format!("{} - {}", source.title, source.artist));
        for attempt in 1..=1000 {
            let suffix = if attempt == 1 {
                String::new()
            } else {
                format!(" ({attempt})")
            };
            let destination = root.join(format!("{stem} (Tuned){suffix}.{}", processed.extension));
            if exists(&destination)?
                || self
                    .store
                    .track_by_path(&path_text(&destination))?
                    .is_some()
            {
                continue;
            }
            ensure_safe_parent(&root, &destination)?;
            check_cancel(&cancel)?;
            match publish(&processed.file, &destination).await {
                Ok(()) => {}
                Err(error) if error.code == "EEXIST" => continue,
                Err(error) => return Err(error),
            }
            // Finish indexing once the new file is visible, even if cancellation arrives now.
            let indexed = async {
                let metadata = tokio::fs::metadata(&destination).await?;
                let mut indexed = index_entry(&destination, &metadata, processed.info, hash)?;
                indexed.source_key = Some(TUNED_TRACK_SOURCE_KEY.into());
                indexed.isrc = indexed.isrc.or_else(|| source.isrc.clone());
                self.store.upsert_track(&indexed)
            }
            .await;
            return indexed.map_err(|error| Error {
                message: format!(
                    "Saved {}. Could not index the tuned copy. {error}",
                    destination.display()
                ),
                ..error
            });
        }
        Err(Error::new(
            "EXISTS",
            "Could not find an unused filename for the tuned copy.",
        ))
    }

    pub async fn export_manifest(&self, file: &Path) -> Result<()> {
        let file = expand_path(file)?;
        if let Some(parent) = file.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut manifest = serde_json::json!({"version": 1, "tracks": self.store.library("")?});
        musicdl_core::json::legacy_number_spelling(&mut manifest);
        let text = serde_json::to_string_pretty(&manifest)? + "\n";
        write_exclusive(&file, &text).await
    }
}

async fn hash_audio(file: &Path) -> Result<String> {
    let path = file.to_path_buf();
    tokio::task::spawn_blocking(move || hash_file(path))
        .await
        .map_err(|error| Error::new("IO", error.to_string()))?
}

fn index_entry(
    file: &Path,
    metadata: &Metadata,
    info: AudioInfo,
    hash: String,
) -> Result<LibraryTrack> {
    Ok(LibraryTrack {
        id: Uuid::new_v4().to_string(),
        path: path_text(file),
        title: clean_text(
            info.tags
                .get("title")
                .map(String::as_str)
                .unwrap_or_else(|| {
                    file.file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or("")
                }),
        ),
        artist: clean_text(
            info.tags
                .get("artist")
                .map(String::as_str)
                .unwrap_or("Unknown Artist"),
        ),
        album: clean_text(info.tags.get("album").map(String::as_str).unwrap_or("")),
        duration: info.duration,
        codec: info.codec,
        bitrate: info.bitrate,
        size: metadata.len(),
        mtime: mtime_ms(metadata)?,
        source_key: None,
        isrc: info.tags.get("isrc").cloned(),
        hash: Some(hash),
    })
}

fn manual_track(source: &LibraryTrack) -> Track {
    Track {
        key: source
            .source_key
            .clone()
            .unwrap_or_else(|| source.id.clone()),
        id: source.id.clone(),
        provider: "ytdlp".into(),
        url: "https://example.invalid".into(),
        title: source.title.clone(),
        artist: Some(source.artist.clone()),
        album: Some(source.album.clone()),
        isrc: source.isrc.clone(),
        confidence: "manual".into(),
        ..Track::default()
    }
}

pub fn extension(file: &Path) -> String {
    file.extension()
        .map(|value| format!(".{}", value.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

fn audio_extension(file: &Path) -> bool {
    matches!(
        extension(file).as_str(),
        ".mp3"
            | ".m4a"
            | ".opus"
            | ".ogg"
            | ".flac"
            | ".wav"
            | ".aiff"
            | ".aif"
            | ".aac"
            | ".alac"
            | ".wma"
            | ".webm"
    )
}

fn normal_canonical(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(value) = text.strip_prefix("\\\\?\\UNC\\") {
            return PathBuf::from(format!("\\\\{value}"));
        }
        if let Some(value) = text.strip_prefix("\\\\?\\") {
            return PathBuf::from(value);
        }
    }
    path
}
