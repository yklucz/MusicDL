use crate::{library::Library, path_text, relative_path, trim_js, write_exclusive};
use musicdl_core::{
    error::{Error, Result},
    safety::{clean_text, expand_path},
    store::Store,
    types::{LibraryTrack, LocalPlaylist},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::Path};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const MAX_PLAYLIST_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParsedM3u {
    pub paths: Vec<String>,
    pub rejected: Vec<String>,
}

pub fn parse_m3u(text: &str, base: &Path) -> Result<ParsedM3u> {
    let mut output = ParsedM3u::default();
    let mut seen = HashSet::new();
    for raw in text.strip_prefix('\u{feff}').unwrap_or(text).split('\n') {
        let line = trim_js(raw);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let scheme = line.split_once("://").is_some_and(|(scheme, _)| {
            scheme
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
                && scheme
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'+' | b'.' | b'-'))
        });
        if line.chars().any(|ch| ch <= '\u{1f}' || ch == '\u{7f}')
            || scheme
            || line
                .get(..5)
                .is_some_and(|value| value.eq_ignore_ascii_case("sdmc:"))
            || line.starts_with("\\\\")
        {
            output.rejected.push(clean_text(line));
            continue;
        }
        let line = if cfg!(windows) {
            line.to_owned()
        } else {
            line.replace('\\', "/")
        };
        let location = path_text(&expand_path(base.join(line))?);
        let key = if cfg!(target_os = "linux") {
            location.clone()
        } else {
            location.to_lowercase()
        };
        if seen.insert(key) {
            output.paths.push(location);
        }
    }
    Ok(output)
}

pub type PlaylistPathMapper<'a> = &'a dyn Fn(&LibraryTrack) -> String;

pub fn render_m3u(tracks: &[LibraryTrack], base: &Path, relative: bool) -> Result<String> {
    render_m3u_with(tracks, base, relative, None)
}

pub fn render_m3u_with(
    tracks: &[LibraryTrack],
    base: &Path,
    relative: bool,
    path_for: Option<PlaylistPathMapper<'_>>,
) -> Result<String> {
    let mut output = String::from("#EXTM3U\n");
    let mut seen = HashSet::new();
    for track in tracks {
        if !seen.insert(&track.path) {
            continue;
        }
        let file = if let Some(path_for) = path_for {
            path_for(track)
        } else if relative {
            path_text(&relative_path(Path::new(&track.path), base))
                .replace(std::path::MAIN_SEPARATOR, "/")
        } else {
            track.path.clone()
        };
        if file.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) || file.starts_with('#') {
            return Err(Error::new(
                "UNSAFE_PATH",
                "A filename cannot safely be represented in M3U.",
            ));
        }
        let duration = (track.duration + 0.5).floor();
        output.push_str(&format!(
            "#EXTINF:{duration:.0},{}\n{file}\n",
            clean_text(&format!("{} - {}", track.artist, track.title))
        ));
    }
    Ok(output)
}

#[derive(Clone)]
pub struct PlaylistManager {
    pub store: Store,
}

#[derive(Debug, Serialize)]
pub struct PlaylistImport {
    pub playlist: LocalPlaylist,
    pub rejected: Vec<String>,
    pub missing: Vec<String>,
}

impl PlaylistManager {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
    pub fn create(&self, name: &str) -> Result<LocalPlaylist> {
        self.store.create_playlist(&valid_name(name)?)
    }
    pub fn rename(&self, id: &str, name: &str) -> Result<()> {
        let name = valid_name(name)?;
        self.store.transaction(|tx| {
            let playlist = find_playlist(tx.playlists()?, id)?;
            tx.rename_playlist(&playlist.id, &name)
        })
    }
    pub fn delete(&self, id: &str) -> Result<()> {
        self.store.transaction(|tx| {
            let playlist = find_playlist(tx.playlists()?, id)?;
            tx.delete_playlist(&playlist.id)
        })
    }
    pub fn add(&self, id: &str, track_ids: &[String]) -> Result<()> {
        self.store.transaction(|tx| {
            let playlist = find_playlist(tx.playlists()?, id)?;
            for track_id in track_ids {
                if tx.track(track_id)?.is_none() {
                    return Err(Error::new(
                        "NOT_FOUND",
                        format!("Track not found: {track_id}"),
                    ));
                }
            }
            let mut ids: Vec<_> = tx
                .playlist_tracks(&playlist.id)?
                .into_iter()
                .map(|track| track.id)
                .collect();
            ids.extend_from_slice(track_ids);
            tx.set_playlist_tracks(&playlist.id, &ids)
        })
    }
    pub fn remove(&self, id: &str, track_ids: &[String]) -> Result<()> {
        let remove: HashSet<_> = track_ids.iter().collect();
        self.store.transaction(|tx| {
            let playlist = find_playlist(tx.playlists()?, id)?;
            let ids = tx
                .playlist_tracks(&playlist.id)?
                .into_iter()
                .filter(|track| !remove.contains(&track.id))
                .map(|track| track.id)
                .collect::<Vec<_>>();
            tx.set_playlist_tracks(&playlist.id, &ids)
        })
    }
    pub fn reorder(&self, id: &str, track_ids: &[String]) -> Result<()> {
        let unique: HashSet<_> = track_ids.iter().collect();
        self.store.transaction(|tx| {
            let playlist = find_playlist(tx.playlists()?, id)?;
            let current = tx.playlist_tracks(&playlist.id)?;
            if unique.len() != track_ids.len()
                || unique.len() != current.len()
                || !current.iter().all(|track| unique.contains(&track.id))
            {
                return Err(Error::new(
                    "SELECTION",
                    "Reorder must contain each current track exactly once.",
                ));
            }
            tx.set_playlist_tracks(&playlist.id, track_ids)
        })
    }
    pub async fn export(&self, id: &str, file: &Path, relative: bool) -> Result<()> {
        let tracks = self.store.transaction(|tx| {
            let playlist = find_playlist(tx.playlists()?, id)?;
            tx.playlist_tracks(&playlist.id)
        })?;
        let file = expand_path(file)?;
        let parent = file
            .parent()
            .ok_or_else(|| Error::new("UNSAFE_PATH", "Invalid playlist path."))?;
        tokio::fs::create_dir_all(parent).await?;
        let text = render_m3u(&tracks, parent, relative)?;
        write_exclusive(&file, &text).await
    }
    pub async fn import(
        &self,
        file: &Path,
        name: &str,
        library: &Library,
    ) -> Result<PlaylistImport> {
        let name = valid_name(name)?;
        let file = expand_path(file)?;
        let metadata = tokio::fs::metadata(&file).await?;
        if !metadata.is_file() {
            return Err(Error::new(
                "INPUT",
                "Use a regular file for playlist import.",
            ));
        }
        if metadata.len() > MAX_PLAYLIST_BYTES {
            return Err(Error::new("IMPORT_LIMIT", "Playlist exceeds 10 MB."));
        }
        let mut bytes = Vec::new();
        tokio::fs::File::open(&file)
            .await?
            .take(MAX_PLAYLIST_BYTES + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() as u64 > MAX_PLAYLIST_BYTES {
            return Err(Error::new("IMPORT_LIMIT", "Playlist exceeds 10 MB."));
        }
        let parent = file
            .parent()
            .ok_or_else(|| Error::new("UNSAFE_PATH", "Invalid playlist path."))?;
        let parsed = parse_m3u(&String::from_utf8_lossy(&bytes), parent)?;
        let mut ids = Vec::new();
        let mut missing = Vec::new();
        for location in parsed.paths {
            match library
                .index(Path::new(&location), CancellationToken::new())
                .await
            {
                Ok(track) => ids.push(track.id),
                Err(_) => missing.push(location),
            }
        }
        let playlist = self.store.transaction(|tx| {
            let playlist = tx.create_playlist(&name)?;
            tx.set_playlist_tracks(&playlist.id, &ids)?;
            Ok(playlist)
        })?;
        Ok(PlaylistImport {
            playlist,
            rejected: parsed.rejected,
            missing,
        })
    }
    pub fn require(&self, id_or_name: &str) -> Result<LocalPlaylist> {
        find_playlist(self.store.playlists()?, id_or_name)
    }
}

fn find_playlist(playlists: Vec<LocalPlaylist>, id_or_name: &str) -> Result<LocalPlaylist> {
    let mut items = playlists
        .into_iter()
        .filter(|item| item.id == id_or_name || item.name == id_or_name);
    let first = items.next();
    if items.next().is_some() {
        return Err(Error::new(
            "NOT_FOUND",
            "Playlist name is ambiguous. Use its ID.",
        ));
    }
    first.ok_or_else(|| Error::new("NOT_FOUND", "Playlist not found."))
}

fn valid_name(name: &str) -> Result<String> {
    let cleaned = clean_text(name);
    let name = trim_js(&cleaned);
    if name.is_empty() || name.encode_utf16().count() > 200 {
        return Err(Error::new(
            "METADATA",
            "Playlist name must contain 1–200 characters.",
        ));
    }
    Ok(name.to_owned())
}
