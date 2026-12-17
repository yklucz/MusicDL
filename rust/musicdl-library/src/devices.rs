use crate::{
    copy_exclusive, library::extension, path_text, playlists::render_m3u_with, publish,
    relative_path, write_exclusive,
};
use musicdl_core::{
    error::{Error, Result},
    safety::{ensure_safe_parent, expand_path, safe_segment},
    types::{LibraryTrack, PlanEntry},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::Path};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOptions {
    pub kind: String,
    pub playlist_name: Option<String>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            kind: "folder".into(),
            playlist_name: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportPlan {
    pub root: String,
    pub entries: Vec<PlanEntry>,
    pub tracks: Vec<LibraryTrack>,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_text: Option<String>,
}

pub fn plan_export(
    tracks: &[LibraryTrack],
    root: &Path,
    options: ExportOptions,
) -> Result<ExportPlan> {
    let root = expand_path(root)?;
    let canary = options.kind == "canary3ds";
    if !canary && options.kind != "folder" {
        return Err(Error::new("FORMAT", "Unknown device integration."));
    }
    let mut destinations = HashSet::new();
    let mut entries = Vec::new();
    let mut output_tracks = Vec::new();
    for track in tracks {
        if canary && (track.codec != "mp3" || extension(Path::new(&track.path)) != ".mp3") {
            return Err(Error::new(
                "FORMAT",
                "Canary3DS export requires MP3 files. Download or convert MP3 copies first.",
            ));
        }
        let folder = if canary {
            root.join("Music").join("MusicDL")
        } else {
            root.clone()
        };
        let destination = folder.join(format!(
            "{}{}",
            safe_segment(&format!("{} - {}", track.title, track.artist)),
            extension(Path::new(&track.path))
        ));
        let destination = path_text(&destination);
        if !destinations.insert(destination.to_lowercase()) {
            return Err(Error::new(
                "COLLISION",
                "Two tracks would have the same export filename. Correct the metadata first.",
            ));
        }
        entries.push(PlanEntry {
            source: track.path.clone(),
            destination: destination.clone(),
        });
        output_tracks.push(LibraryTrack {
            path: destination,
            ..track.clone()
        });
    }
    let playlist_path = options
        .playlist_name
        .as_ref()
        .filter(|name| !name.is_empty())
        .map(|name| {
            let file = if canary {
                root.join("3ds")
                    .join("Canary")
                    .join("Playlists")
                    .join(format!("{}.m3u", safe_segment(name)))
            } else {
                root.join(format!("{}.m3u8", safe_segment(name)))
            };
            path_text(&file)
        });
    let playlist_text = if let Some(playlist_path) = &playlist_path {
        let parent = Path::new(playlist_path)
            .parent()
            .ok_or_else(|| Error::new("UNSAFE_PATH", "Invalid playlist path."))?;
        let mapper = |track: &LibraryTrack| {
            format!(
                "sdmc:/{}",
                path_text(&relative_path(Path::new(&track.path), &root))
                    .replace(std::path::MAIN_SEPARATOR, "/")
            )
        };
        Some(render_m3u_with(
            &output_tracks,
            parent,
            true,
            if canary { Some(&mapper) } else { None },
        )?)
    } else {
        None
    };
    Ok(ExportPlan {
        root: path_text(&root),
        entries,
        tracks: tracks.to_vec(),
        kind: options.kind,
        playlist_path,
        playlist_text,
    })
}

pub async fn execute_export(plan: &ExportPlan) -> Result<()> {
    for entry in &plan.entries {
        if tokio::fs::try_exists(&entry.destination).await? {
            return Err(Error::new(
                "EXISTS",
                format!("Export destination already exists: {}", entry.destination),
            ));
        }
        let metadata = tokio::fs::symlink_metadata(&entry.source).await?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(Error::new(
                "UNSAFE_PATH",
                "Export source is not a regular file.",
            ));
        }
    }
    if let Some(file) = &plan.playlist_path
        && tokio::fs::try_exists(file).await?
    {
        return Err(Error::new(
            "EXISTS",
            format!("Playlist already exists: {file}"),
        ));
    }
    let root = Path::new(&plan.root);
    ensure_safe_parent(root, root.join("placeholder"))?;
    let staging = tempfile::Builder::new()
        .prefix(".musicdl-export-")
        .tempdir_in(root)?;
    for (index, entry) in plan.entries.iter().enumerate() {
        let destination = Path::new(&entry.destination);
        ensure_safe_parent(root, destination)?;
        let temporary = staging.path().join(format!("track-{index}"));
        copy_exclusive(Path::new(&entry.source), &temporary).await?;
        publish(&temporary, destination).await?;
    }
    if let (Some(file), Some(text)) = (&plan.playlist_path, &plan.playlist_text) {
        ensure_safe_parent(root, Path::new(file))?;
        write_exclusive(Path::new(file), text).await?;
    }
    Ok(())
}
