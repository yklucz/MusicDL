use serde::{Deserialize, Serialize};

pub type Provider = String;
pub type AudioFormat = String;
pub type JobStatus = String;

// Legacy JSON readers accepted explicit nulls as well as missing optional keys.
// Retain null keys in extra while keeping the public Option API for Rust callers.
macro_rules! persisted_type {
    ($name:ident { $( $kind:ident $field:ident : $ty:ty => $key:literal ),* $(,)? }) => {
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct $name {
            $(pub $field: persisted_type!(@ty $kind $ty),)*
            pub extra: serde_json::Map<String, serde_json::Value>,
        }
        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok,S::Error> {
                let mut object=serde_json::Map::new();
                $(persisted_type!(@write $kind object self $field $key);)*
                for (key,value) in &self.extra {
                    if ![$($key),*].contains(&key.as_str()) { object.insert(key.clone(),value.clone()); }
                }
                let mut value = serde_json::Value::Object(object);
                crate::json::legacy_number_spelling(&mut value);
                value.serialize(serializer)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer:D)->std::result::Result<Self,D::Error> {
                let mut object=serde_json::Map::<String,serde_json::Value>::deserialize(deserializer)?;
                $(let $field: persisted_type!(@ty $kind $ty)=persisted_type!(@read $kind object $key D);)*
                Ok(Self { $($field,)* extra:object })
            }
        }
    };
    (@ty required $ty:ty)=>{$ty};
    (@ty optional $ty:ty)=>{Option<$ty>};
    (@write required $object:ident $self:ident $field:ident $key:literal)=>{
        $object.insert($key.into(),serde_json::to_value(&$self.$field).map_err(serde::ser::Error::custom)?);
    };
    (@write optional $object:ident $self:ident $field:ident $key:literal)=>{
        if let Some(value)=&$self.$field {
            $object.insert($key.into(),serde_json::to_value(value).map_err(serde::ser::Error::custom)?);
        } else if $self.extra.get($key).is_some_and(serde_json::Value::is_null) {
            $object.insert($key.into(),serde_json::Value::Null);
        }
    };
    (@read required $object:ident $key:literal $deserializer:ident)=>{
        serde_json::from_value($object.remove($key).ok_or_else(|| <$deserializer::Error as serde::de::Error>::missing_field($key))?).map_err(serde::de::Error::custom)?
    };
    (@read optional $object:ident $key:literal $deserializer:ident)=>{
        match $object.get($key) {
            None | Some(serde_json::Value::Null)=>None,
            Some(_)=>Some(serde_json::from_value($object.remove($key).ok_or_else(|| <$deserializer::Error as serde::de::Error>::missing_field($key))?).map_err(serde::de::Error::custom)?),
        }
    };
}

persisted_type!(SourceInfo {
    optional codec: String => "codec",
    optional extension: String => "extension",
    optional bitrate: f64 => "bitrate",
    optional lossless: bool => "lossless",
});

persisted_type!(Track {
    required key: String => "key",
    required id: String => "id",
    required provider: Provider => "provider",
    required url: String => "url",
    required title: String => "title",
    optional artist: String => "artist",
    optional album: String => "album",
    optional album_artist: String => "albumArtist",
    optional release_date: String => "releaseDate",
    optional track_number: f64 => "trackNumber",
    optional disc_number: f64 => "discNumber",
    optional genre: String => "genre",
    optional duration: f64 => "duration",
    optional artwork_url: String => "artworkUrl",
    optional isrc: String => "isrc",
    optional source: SourceInfo => "source",
    optional collection_position: f64 => "collectionPosition",
    required confidence: String => "confidence",
});

impl Track {
    pub const SPOTIFY_TEXT_KEY_PREFIX: &str = "spotify-text:";

    pub fn is_spotify_text_entry(&self) -> bool {
        self.provider == "spotify" && self.key.starts_with(Self::SPOTIFY_TEXT_KEY_PREFIX)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    pub id: String,
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    pub kind: String,
    pub tracks: Vec<Track>,
    pub total_count: usize,
    pub unavailable_count: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionDestination {
    pub key: String,
    pub root: String,
    pub directory: String,
    pub title: String,
    pub url: String,
    pub kind: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ResolvedInput {
    Track {
        track: Track,
    },
    Collection {
        collection: Collection,
    },
    Context {
        track: Track,
        #[serde(rename = "collectionUrl")]
        collection_url: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Selection {
    pub tracks: Vec<Track>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<Collection>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SelectionFlags {
    pub single: bool,
    pub playlist: bool,
    pub yes: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tools {
    pub ytdlp: String,
    pub ffmpeg: String,
    pub ffprobe: String,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            ytdlp: "yt-dlp".into(),
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
        }
    }
}

persisted_type!(Progress {
    optional percent: f64 => "percent",
    optional speed: f64 => "speed",
    optional eta: f64 => "eta",
    required stage: String => "stage",
});

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioInfo {
    pub duration: f64,
    pub codec: String,
    pub bitrate: f64,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The serialized array length identifies the frequency layout in settings and jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EqBands {
    Legacy([i8; 5]),
    Six([i8; 6]),
}

impl Default for EqBands {
    fn default() -> Self {
        Self::Legacy([0; 5])
    }
}

impl EqBands {
    pub const fn frequencies(self) -> &'static [u16] {
        match self {
            Self::Legacy(_) => &[80, 250, 1_000, 4_000, 10_000],
            Self::Six(_) => &[60, 150, 400, 1_000, 2_400, 15_000],
        }
    }

    pub fn gains(&self) -> &[i8] {
        match self {
            Self::Legacy(gains) => gains,
            Self::Six(gains) => gains,
        }
    }

    pub fn gains_mut(&mut self) -> &mut [i8] {
        match self {
            Self::Legacy(gains) => gains,
            Self::Six(gains) => gains,
        }
    }

    pub fn is_flat(self) -> bool {
        self.gains().iter().all(|&gain| gain == 0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct AudioTuning {
    pub bitrate_kbps: Option<u16>,
    pub gains: EqBands,
}

pub fn bitrate_choices(format: &str) -> &'static [u16] {
    match format {
        "mp3" | "m4a" => &[128, 192, 256, 320],
        "opus" => &[96, 128, 160, 192, 256],
        _ => &[],
    }
}

impl AudioTuning {
    pub fn defaults(format: &str) -> Self {
        Self {
            bitrate_kbps: (format == "mp3").then_some(320),
            gains: EqBands::Six([0; 6]),
        }
    }

    pub fn for_format(mut self, format: &str) -> Self {
        self.bitrate_kbps = self
            .bitrate_kbps
            .filter(|rate| bitrate_choices(format).contains(rate));
        if format == "original" {
            self.gains.gains_mut().fill(0);
        }
        self
    }

    pub fn matches_encoding(&self, other: &Self) -> bool {
        self.bitrate_kbps == other.bitrate_kbps
            && (self.gains == other.gains || (self.gains.is_flat() && other.gains.is_flat()))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JobDownloadOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tuning: Option<AudioTuning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_reservation: Option<OutputReservation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputReservation {
    pub root: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadSelection {
    pub track: Track,
    pub source: DownloadSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DownloadSource {
    Job {
        id: String,
        reused: bool,
    },
    File {
        path: String,
        sha256: Option<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub track: Track,
    pub format: AudioFormat,
    pub status: JobStatus,
    pub attempts: u32,
    pub created_at: i64,
    pub updated_at: i64,
    pub next_attempt_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_info: Option<AudioInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<CollectionDestination>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_options: Option<JobDownloadOptions>,
}

/// Source key reserved for copies produced by Tune.
pub const TUNED_TRACK_SOURCE_KEY: &str = "musicdl:tuned";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryTrack {
    pub id: String,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: f64,
    pub codec: String,
    pub bitrate: f64,
    pub size: u64,
    pub mtime: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalPlaylist {
    pub id: String,
    pub name: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub source: String,
    pub destination: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: i64,
    pub job_id: String,
    pub title: String,
    pub status: String,
    pub message: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadPlaylist {
    pub id: String,
    pub name: String,
    pub tracks: Vec<Track>,
    pub playlist_id: String,
    pub output_path: String,
    pub status: String,
    pub format: AudioFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<CollectionDestination>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<Vec<DownloadSelection>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistPublication {
    pub root: String,
    pub contents: String,
    pub track_ids: Vec<String>,
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<Vec<PlaylistAudio>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistAudio {
    pub path: String,
    pub sha256: String,
}
