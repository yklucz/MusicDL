use crate::{
    collections::{CollectionFolders, collection_key, output_path},
    manager::{
        compatible_format, compatible_saved_tuning, effective_tuning, indexed_file_is_current,
        same_recording,
    },
    manifest::{Manifest, is_spotify_playlist, register_skip_run},
};
use musicdl_core::{
    error::{Error, Result},
    safety::{contained, exists, expand_path, hash_file, home_dir, safe_segment},
    settings::Settings,
    store::{Store, StoreTransaction, now_ms},
    types::{
        AudioTuning, Collection, CollectionDestination, DownloadSelection, DownloadSource, Job,
        JobDownloadOptions, LibraryTrack, OutputReservation, Selection, Track,
    },
};
use musicdl_library::{check_cancel, path_text};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub enum LocalPlaylistRequest {
    Auto,
    Named(String),
}

#[derive(Debug, Default, Serialize)]
pub struct EnqueueResult {
    pub added: Vec<Job>,
    pub skipped: Vec<Track>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<CollectionDestination>,
}

pub(crate) struct EnrollmentOptions {
    pub format: String,
    pub batch_id: Option<String>,
    pub playlist: Option<LocalPlaylistRequest>,
    pub download: Option<JobDownloadOptions>,
}

#[derive(Default)]
struct Group {
    selection: Selection,
    track_indices: HashMap<(String, Option<String>), usize>,
}

pub(crate) fn group_selections(
    selections: Vec<Selection>,
    playlist_folders: bool,
) -> Result<Vec<Selection>> {
    let mut groups = Vec::<Group>::new();
    let mut collection_indices = HashMap::new();
    for Selection { tracks, collection } in selections {
        let key = if playlist_folders {
            collection.as_ref().map(collection_key).transpose()?
        } else {
            None
        };
        let index = *collection_indices.entry(key).or_insert_with(|| {
            groups.push(Group::default());
            groups.len() - 1
        });
        let group = &mut groups[index];
        if group.selection.collection.is_none() {
            group.selection.collection = collection;
        }
        for track in tracks {
            let album = if track.is_spotify_text_entry() {
                track.album.clone()
            } else {
                None
            };
            match group.track_indices.entry((track.key.clone(), album)) {
                Entry::Vacant(entry) => {
                    entry.insert(group.selection.tracks.len());
                    group.selection.tracks.push(track);
                }
                Entry::Occupied(entry) => {
                    let existing = &mut group.selection.tracks[*entry.get()];
                    // Keep the first selected Spotify occurrence and its provider position.
                    if existing.provider != "spotify" || existing.collection_position.is_none() {
                        *existing = track;
                    }
                }
            }
        }
    }
    Ok(groups.into_iter().map(|group| group.selection).collect())
}

pub(crate) struct VerifiedAlbum {
    pub hash: String,
    pub album: Option<String>,
}

struct OutputRoots<'a> {
    override_root: Option<&'a str>,
    default_root: &'a Path,
    spotify_root: Option<PathBuf>,
}

impl<'a> OutputRoots<'a> {
    fn new(settings: &'a Settings, options: &'a EnrollmentOptions) -> Self {
        let override_root = options
            .download
            .as_ref()
            .and_then(|options| options.output_root.as_deref());
        let default_root = Path::new(override_root.unwrap_or(&settings.downloads_dir));
        let spotify_root = if override_root.is_none() && options.download.is_some() {
            home_dir()
                .ok()
                .map(|home| home.join("Music/MusicDL"))
                .filter(|music| default_root == music.join("Downloads"))
        } else {
            None
        };
        Self {
            override_root,
            default_root,
            spotify_root,
        }
    }

    fn collection_root(&self, tx: &StoreTransaction<'_>, collection: &Collection) -> Result<&Path> {
        if let Some(spotify_root) = &self.spotify_root
            && is_spotify_playlist(&collection.url, &collection.kind)
            && tx
                .collection_destination(
                    &collection_key(collection)?,
                    &path_text(self.default_root),
                )?
                .is_none()
        {
            return Ok(spotify_root);
        }
        Ok(self.default_root)
    }
}

pub(crate) fn album_candidates(
    store: &Store,
    groups: &[Selection],
    settings: &Settings,
    options: &EnrollmentOptions,
    cancel: &CancellationToken,
) -> Result<HashSet<PathBuf>> {
    let roots = OutputRoots::new(settings, options);
    store.transaction(|tx| {
        let mut paths = HashSet::new();
        for group in groups {
            let mut tracks = group
                .tracks
                .iter()
                .filter(|track| track.is_spotify_text_entry())
                .peekable();
            if tracks.peek().is_none() {
                continue;
            }
            let collection = group
                .collection
                .as_ref()
                .filter(|_| settings.playlist_folders);
            let destination = if let Some(collection) = collection {
                let root = expand_path(roots.collection_root(tx, collection)?)?;
                let destination =
                    tx.collection_destination(&collection_key(collection)?, &path_text(&root))?;
                // A new collection folder has no prior audio, even if it will borrow audio later.
                if destination.is_none() {
                    continue;
                }
                destination
            } else {
                None
            };
            let manifest = destination
                .as_ref()
                .filter(|dest| is_spotify_playlist(&dest.url, &dest.kind))
                .and_then(|dest| Manifest::read(dest).ok().flatten());
            for track in tracks {
                check_cancel(cancel)?;
                if let Some((manifest, destination)) = manifest.as_ref().zip(destination.as_ref()) {
                    paths.extend(
                        manifest
                            .completed_files(
                                Path::new(&destination.directory),
                                track,
                                &options.format,
                            )
                            .map(|(path, _)| path),
                    );
                }
                for indexed in indexed_candidates(
                    tx,
                    track,
                    &options.format,
                    destination.as_ref(),
                    roots.override_root,
                )? {
                    paths.insert(PathBuf::from(indexed.path));
                }
            }
        }
        Ok(paths)
    })
}

pub(crate) fn commit(
    store: &Store,
    groups: &[Selection],
    settings: &Settings,
    options: &EnrollmentOptions,
    cancel: &CancellationToken,
    verified_albums: &HashMap<PathBuf, VerifiedAlbum>,
) -> Result<Vec<EnqueueResult>> {
    check_cancel(cancel)?;
    let roots = OutputRoots::new(settings, options);
    CollectionFolders::transaction(store, |tx, folders| {
        let mut results = Vec::with_capacity(groups.len());
        for group in groups.iter().filter(|group| !group.tracks.is_empty()) {
            check_cancel(cancel)?;
            let destination = group
                .collection
                .as_ref()
                .filter(|_| settings.playlist_folders)
                .map(|collection| {
                    folders.reserve(tx, roots.collection_root(tx, collection)?, collection)
                })
                .transpose()?;
            let (result, selection) = insert_jobs(
                tx,
                &group.tracks,
                settings,
                options,
                destination,
                cancel,
                verified_albums,
            )?;
            if let Some(destination) = &result.destination {
                register_skip_run(tx, destination, &selection)?;
                if !result.skipped.is_empty() {
                    crate::manifest::mark_pending(tx, destination)?;
                }
            }
            if let Some(playlist) = &options.playlist {
                register_playlist(
                    tx,
                    &roots,
                    group,
                    options,
                    result.destination.as_ref(),
                    playlist,
                    &selection,
                )?;
            }
            results.push(result);
        }
        check_cancel(cancel)?;
        Ok(results)
    })
}

fn insert_jobs(
    tx: &StoreTransaction<'_>,
    tracks: &[Track],
    settings: &Settings,
    options: &EnrollmentOptions,
    destination: Option<CollectionDestination>,
    cancel: &CancellationToken,
    verified_albums: &HashMap<PathBuf, VerifiedAlbum>,
) -> Result<(EnqueueResult, Vec<DownloadSelection>)> {
    let mut result = EnqueueResult {
        destination,
        ..EnqueueResult::default()
    };
    let now = now_ms();
    let format = &options.format;
    let manifest = result
        .destination
        .as_ref()
        .filter(|dest| is_spotify_playlist(&dest.url, &dest.kind))
        .and_then(|dest| Manifest::read(dest).ok().flatten());
    let output_root = options
        .download
        .as_ref()
        .and_then(|options| options.output_root.as_deref());
    let requested = effective_tuning(options.download.as_ref());
    let mut selection = Vec::with_capacity(tracks.len());
    for track in tracks {
        check_cancel(cancel)?;
        let destination = result.destination.as_ref();
        let (root, path) = output_path(settings, track, destination, output_root, format)?;
        let path = expand_path(&path)?;
        let base = OutputReservation {
            root: path_text(&expand_path(root)?),
            path: path_text(&path),
        };
        let at_path = tx.active_output_at(&base.path)?;
        let active = tx.active_duplicates_at(track, format, destination, output_root)?;
        let legacy_at_path = active.iter().find(|job| {
            job.download_options
                .as_ref()
                .is_none_or(|options| options.output_reservation.is_none())
        });
        if track.is_spotify_text_entry()
            && at_path.as_ref().or(legacy_at_path).is_some_and(|job| {
                !same_recording(&job.track, track) || job.track.album != track.album
            })
        {
            return Err(Error::new(
                "ALBUM_CONFLICT",
                format!(
                    "{} conflicts with a queued job. Review that job or choose a different output filename.",
                    track.title
                ),
            ));
        }
        let matching = at_path.iter().chain(&active).find(|job| {
            same_recording(&job.track, track)
                && job.format == *format
                && job
                    .download_options
                    .as_ref()
                    .and_then(|options| options.tuning.as_ref())
                    .is_some_and(|tuning| tuning.matches_encoding(&requested))
                && (!track.is_spotify_text_entry()
                    || (job.track.album == track.album
                        && job
                            .download_options
                            .as_ref()
                            .and_then(|options| options.output_reservation.as_ref())
                            .is_none_or(|output| {
                                Path::new(&output.path).parent() == path.parent()
                            })))
        });
        let (source, occupied_extensions) = if let Some(job) = matching {
            (
                Some(DownloadSource::Job {
                    id: job.id.clone(),
                    reused: true,
                }),
                Vec::new(),
            )
        } else {
            already_downloaded(
                tx,
                track,
                settings,
                options,
                destination,
                manifest.as_ref(),
                verified_albums,
            )?
        };
        let source = if let Some(source) = source {
            result.skipped.push(track.clone());
            source
        } else {
            let mut download_options = options.download.clone().unwrap_or_default();
            download_options.tuning = Some(requested.clone());
            download_options.output_reservation = if at_path.is_some()
                || legacy_at_path.is_some()
                || !occupied_extensions.is_empty()
                || exists(&path)?
            {
                Some(reserve_tuning_variant(
                    tx,
                    base,
                    &requested,
                    &occupied_extensions,
                )?)
            } else {
                track.is_spotify_text_entry().then_some(base)
            };
            let job = Job {
                id: Uuid::new_v4().to_string(),
                track: track.clone(),
                format: format.clone(),
                status: "queued".into(),
                created_at: now,
                updated_at: now,
                batch_id: options.batch_id.clone(),
                destination: result.destination.clone(),
                download_options: Some(download_options),
                ..Job::default()
            };
            tx.add_job(&job)?;
            let source = DownloadSource::Job {
                id: job.id.clone(),
                reused: false,
            };
            result.added.push(job);
            source
        };
        selection.push(DownloadSelection {
            track: track.clone(),
            source,
        });
    }
    Ok((result, selection))
}

pub(crate) fn find_active_job(
    tx: &StoreTransaction<'_>,
    track: &Track,
    format: &str,
    destination: Option<&CollectionDestination>,
    output_root: Option<&str>,
    reservation: Option<&OutputReservation>,
) -> Result<Option<Job>> {
    if let Some(reservation) = reservation {
        tx.active_output_at(&reservation.path)
    } else {
        tx.active_unreserved_duplicate_at(track, format, destination, output_root)
    }
}

fn reserve_tuning_variant(
    tx: &StoreTransaction<'_>,
    mut base: OutputReservation,
    tuning: &AudioTuning,
    occupied_extensions: &[String],
) -> Result<OutputReservation> {
    let path = Path::new(&base.path);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("Track");
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let bitrate = tuning
        .bitrate_kbps
        .map_or_else(|| "Auto bitrate".into(), |rate| format!("{rate} kbps"));
    for index in 1..=10_000 {
        let suffix = if index == 1 {
            format!(" - {bitrate}")
        } else {
            format!(" - {bitrate} ({index})")
        };
        let end = stem.floor_char_boundary(180 - suffix.len());
        let variant =
            path.with_file_name(format!("{}{suffix}.{extension}", stem[..end].trim_end()));
        let variant_text = path_text(&variant);
        if tx.active_output_at(&variant_text)?.is_some() || exists(&variant)? {
            continue;
        }
        let mut taken = false;
        for ext in occupied_extensions {
            if exists(variant.with_extension(ext))? {
                taken = true;
                break;
            }
        }
        if !taken {
            base.path = variant_text;
            return Ok(base);
        }
    }
    Err(Error::new(
        "EXISTS",
        format!(
            "No available filename for {}. Choose a separate directory with --out.",
            path.display()
        ),
    ))
}

fn indexed_candidates(
    tx: &StoreTransaction<'_>,
    track: &Track,
    format: &str,
    destination: Option<&CollectionDestination>,
    output_root: Option<&str>,
) -> Result<Vec<LibraryTrack>> {
    let mut candidates = Vec::new();
    for duplicate in tx.duplicates_for(track)? {
        let in_destination = destination.map_or_else(
            || output_root.is_none_or(|root| contained(root, &duplicate.path)),
            |target| Path::new(&duplicate.path).parent() == Some(Path::new(&target.directory)),
        );
        if in_destination
            && compatible_format(&duplicate, format, |path| tx.has_original_output(path))?
            && indexed_file_is_current(&duplicate)?
        {
            candidates.push(duplicate);
        }
    }
    Ok(candidates)
}

fn already_downloaded(
    tx: &StoreTransaction<'_>,
    track: &Track,
    settings: &Settings,
    options: &EnrollmentOptions,
    destination: Option<&CollectionDestination>,
    manifest: Option<&Manifest>,
    verified_albums: &HashMap<PathBuf, VerifiedAlbum>,
) -> Result<(Option<DownloadSource>, Vec<String>)> {
    let format = &options.format;
    let output_root = options
        .download
        .as_ref()
        .and_then(|options| options.output_root.as_deref());
    let mut paths = indexed_candidates(tx, track, format, destination, output_root)?
        .into_iter()
        .map(|track| PathBuf::from(track.path))
        .collect::<HashSet<_>>();
    if let Some((manifest, destination)) = manifest.zip(destination) {
        paths.extend(manifest.verified_files(Path::new(&destination.directory), track, format)?);
    }
    let requested = effective_tuning(options.download.as_ref());
    let mut tuning_conflict = false;
    let mut sorted_paths = paths.iter().collect::<Vec<_>>();
    sorted_paths.sort_unstable();
    for path in sorted_paths {
        let mut sha256 = None;
        if track.is_spotify_text_entry() {
            let Some(verified) = verified_albums
                .get(path)
                .filter(|verified| verified.album == track.album)
            else {
                continue;
            };
            if hash_file(path)? != verified.hash {
                continue;
            }
            sha256 = Some(verified.hash.clone());
        }
        let file = path_text(path);
        let completed = tx.completed_job_at(&file, format)?;
        if !compatible_saved_tuning(&requested, completed.as_ref(), |expected| {
            let current = match &sha256 {
                Some(hash) => hash,
                None => sha256.insert(hash_file(path)?),
            };
            Ok(current == expected)
        })? {
            tuning_conflict = true;
            continue;
        }
        if sha256.is_none() && options.playlist.is_some() {
            sha256 = Some(hash_file(path)?);
        }
        return Ok((
            Some(DownloadSource::File { path: file, sha256 }),
            Vec::new(),
        ));
    }
    if !track.is_spotify_text_entry() && !tuning_conflict {
        return Ok((None, Vec::new()));
    }
    // For original-format jobs, the exact container is known only after staging.
    // Check the known containers and keep the final exclusive publication check.
    let extensions = if format == "original" {
        paths
            .iter()
            .filter_map(|path| path.extension()?.to_str())
            .collect::<HashSet<_>>()
    } else if paths.is_empty() {
        HashSet::new()
    } else {
        HashSet::from([format.as_str()])
    };
    for extension in &extensions {
        let (_, target) = output_path(settings, track, destination, output_root, extension)?;
        if exists(&target)? {
            if tuning_conflict {
                return Ok((None, extensions.into_iter().map(str::to_owned).collect()));
            }
            return Err(Error::new(
                "ALBUM_CONFLICT",
                format!(
                    "The saved album tag could not be verified as matching the request for {}. Correct the file with library edit --write-tags or choose a different output directory. Existing file: {}",
                    track.title,
                    target.display(),
                ),
            ));
        }
    }
    Ok((None, Vec::new()))
}

fn register_playlist(
    tx: &StoreTransaction<'_>,
    roots: &OutputRoots<'_>,
    group: &Selection,
    options: &EnrollmentOptions,
    destination: Option<&CollectionDestination>,
    request: &LocalPlaylistRequest,
    selection: &[DownloadSelection],
) -> Result<()> {
    let name = match request {
        LocalPlaylistRequest::Named(name) => name,
        LocalPlaylistRequest::Auto => group
            .collection
            .as_ref()
            .map(|collection| collection.title.as_str())
            .unwrap_or("MusicDL Downloads"),
    };
    let directory = destination
        .map(|destination| PathBuf::from(&destination.directory))
        .unwrap_or_else(|| roots.default_root.join("Playlists"));
    let file = directory.join(format!("{}.m3u8", safe_segment(name)));
    let batch = tx.create_download_playlist_at(
        name,
        &group.tracks,
        &path_text(&file),
        &options.format,
        destination,
        roots.override_root,
    )?;
    tx.set_download_playlist_selection(&batch.id, selection)
}
