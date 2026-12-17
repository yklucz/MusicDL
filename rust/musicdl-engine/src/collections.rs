use musicdl_core::{
    error::{Error, Result},
    safety::{contained, expand_path, safe_segment},
    settings::Settings,
    store::{Store, StoreTransaction},
    types::{Collection, CollectionDestination, Track},
};
use musicdl_library::path_text;
use musicdl_media::audio::filename_for;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

pub fn collection_key(collection: &Collection) -> Result<String> {
    let url = url::Url::parse(&collection.url)
        .map_err(|_| Error::new("INVALID_URL", "Invalid collection URL."))?;
    let host = url.host_str().unwrap_or_default().to_lowercase();
    let provider = if matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "music.youtube.com" | "m.youtube.com"
    ) {
        "youtube.com"
    } else {
        &host
    };
    let identity = serde_json::to_vec(&(provider, &collection.kind, &collection.id))?;
    Ok(format!("{:x}", Sha256::digest(identity)))
}

pub fn collection_directory(destination: &CollectionDestination) -> Result<PathBuf> {
    let root = Path::new(&destination.root);
    let directory = Path::new(&destination.directory);
    if !root.is_absolute()
        || !directory.is_absolute()
        || !contained(root, directory)
        || directory.parent() != Some(root)
    {
        return Err(Error::new(
            "UNSAFE_PATH",
            "Unsafe stored collection destination.",
        ));
    }
    Ok(directory.to_path_buf())
}

pub(crate) fn output_path<'a>(
    settings: &'a Settings,
    track: &Track,
    destination: Option<&'a CollectionDestination>,
    output_root: Option<&'a str>,
    extension: &str,
) -> Result<(&'a Path, PathBuf)> {
    let root = Path::new(
        destination
            .map(|destination| destination.root.as_str())
            .or(output_root)
            .unwrap_or(&settings.downloads_dir),
    );
    let directory = if let Some(destination) = destination {
        collection_directory(destination)?
    } else if settings.structure == "artist-album" {
        root.join(safe_segment(
            track.artist.as_deref().unwrap_or("Unknown Artist"),
        ))
        .join(safe_segment(
            track.album.as_deref().unwrap_or("Unknown Album"),
        ))
    } else {
        root.to_path_buf()
    };
    Ok((
        root,
        directory.join(filename_for(track, extension, &settings.filename_template)?),
    ))
}

pub async fn reserve_collection_folder(
    store: &Store,
    downloads_dir: &Path,
    collection: &Collection,
) -> Result<CollectionDestination> {
    let store = store.clone();
    let root = downloads_dir.to_path_buf();
    let collection = collection.clone();
    tokio::task::spawn_blocking(move || {
        CollectionFolders::transaction(&store, |tx, folders| {
            folders.reserve(tx, &root, &collection)
        })
    })
    .await
    .map_err(|error| Error::new("IO", error.to_string()))?
}

#[derive(Default)]
pub(crate) struct CollectionFolders {
    created: Vec<PathBuf>,
}

impl CollectionFolders {
    pub(crate) fn transaction<T>(
        store: &Store,
        action: impl FnOnce(&StoreTransaction<'_>, &mut Self) -> Result<T>,
    ) -> Result<T> {
        let mut folders = Self::default();
        let result = store.transaction(|tx| action(tx, &mut folders))?;
        folders.created.clear();
        Ok(result)
    }

    pub(crate) fn reserve(
        &mut self,
        tx: &StoreTransaction<'_>,
        downloads_dir: &Path,
        collection: &Collection,
    ) -> Result<CollectionDestination> {
        let root = expand_path(downloads_dir)?;
        let root_text = path_text(&root);
        let key = collection_key(collection)?;
        if let Some(previous) = tx.collection_destination(&key, &root_text)? {
            collection_directory(&previous)?;
            return Ok(previous);
        }
        fs::create_dir_all(&root)?;
        let occupied = fs::read_dir(&root)?
            .map(|entry| {
                let name = entry?.file_name();
                Ok(name
                    .to_string_lossy()
                    .nfc()
                    .collect::<String>()
                    .to_lowercase())
            })
            .collect::<Result<HashSet<_>>>()?;
        let title = safe_segment(&collection.title);
        for attempt in 0..1000 {
            let suffix = match attempt {
                0 => String::new(),
                1 => format!(" [{}]", &key[..8]),
                _ => format!(" [{}] ({attempt})", &key[..8]),
            };
            let name = title.clone() + &suffix;
            if occupied.contains(&name.nfc().collect::<String>().to_lowercase()) {
                continue;
            }
            let directory = root.join(name);
            let destination = CollectionDestination {
                key: key.clone(),
                root: root_text.clone(),
                directory: path_text(&directory),
                title: collection.title.clone(),
                url: collection.url.clone(),
                kind: collection.kind.clone(),
                ..CollectionDestination::default()
            };
            // Keep a reserved path distinct even when its folder is temporarily missing.
            match tx.transaction(|tx| {
                let reserved = tx.reserve_collection(&destination)?;
                fs::create_dir(&directory)?;
                self.created.push(directory);
                Ok(reserved)
            }) {
                Ok(destination) => return Ok(destination),
                Err(error)
                    if error.code == "EEXIST"
                        || error.message.contains(
                            "UNIQUE constraint failed: collection_destinations.path_key",
                        ) => {}
                Err(error) => return Err(error),
            }
        }
        Err(Error::new(
            "EXISTS",
            "Could not reserve a distinct collection folder. Choose another downloads directory.",
        ))
    }
}

impl Drop for CollectionFolders {
    fn drop(&mut self) {
        // Only remove empty directories which this transaction created.
        for directory in &self.created {
            let _ = fs::remove_dir(directory);
        }
    }
}
