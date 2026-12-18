use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
pub use musicdl_core::prompts::MetadataProgress;
use musicdl_core::{
    error::{Error, Result},
    safety::redact,
    types::{Collection, ResolvedInput},
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    metadata::{PlaylistPages, public_spotify_track, spotify_artist_names},
    spotify_api::PublicPlaylist,
    spotify_page, spotify_track_list,
};

#[async_trait]
pub trait Catalog: Send + Sync {
    async fn query(&mut self, operation: &str, variables: Value) -> Result<Value>;
}
struct PublicCatalog(spotapi::SpotApiClient);
#[async_trait]
impl Catalog for PublicCatalog {
    async fn query(&mut self, operation: &str, variables: Value) -> Result<Value> {
        let kind = if operation == "getTrack" {
            "track"
        } else {
            "album"
        };
        if variables["offset"].as_u64().unwrap_or(0) == 0
            && let Some(id) = variables["uri"]
                .as_str()
                .and_then(|uri| uri.rsplit(':').next())
        {
            match spotify_page::read(kind, id).await {
                Ok(entity) => {
                    let key = if kind == "track" {
                        "trackUnion"
                    } else {
                        "albumUnion"
                    };
                    return Ok(serde_json::json!({"data":{(key):entity}}));
                }
                Err(error) if error.code != "PUBLIC_PAGE_FORMAT" => return Err(error),
                Err(_) => {}
            }
        }
        let result = self.0.query(operation, variables.clone()).await;
        let result = if result.as_ref().err().is_some_and(|error| {
            let detail = error.to_string().to_ascii_lowercase();
            detail.contains("401") || detail.contains("invalid_clienttoken")
        }) {
            self.0 = spotapi::SpotApiClient::new();
            self.0.query(operation, variables).await
        } else {
            result
        };
        result.map_err(|error| {
            let detail = error.to_string().to_ascii_lowercase();
            let category = [
                ("could not find hash", "query unavailable"),
                ("401", "authorization denied"),
                ("403", "access denied"),
                ("404", "item not found"),
                ("429", "rate limit"),
                ("client token", "guest authentication"),
                ("failed to fetch", "network request"),
                ("could not find web-player", "web client unavailable"),
                ("map", "query discovery"),
            ]
            .into_iter()
            .find(|(key, _)| detail.contains(key))
            .map(|(_, label)| label)
            .unwrap_or("response unavailable");
            Error::retryable(
                "METADATA",
                format!("Spotify public metadata request failed ({category})."),
            )
        })
    }
}
pub type CatalogFactory = Arc<dyn Fn() -> Box<dyn Catalog> + Send + Sync>;

pub type MetadataReporter = Arc<dyn Fn(Option<MetadataProgress>) + Send + Sync>;
pub type PagerFactory = Arc<dyn Fn(&str) -> Box<dyn PlaylistPager> + Send + Sync>;

#[async_trait]
pub trait PlaylistPager: Send {
    async fn page(&mut self, limit: u32, offset: u32) -> Result<Value>;
}

pub fn native_playlist_pager(id: &str) -> Box<dyn PlaylistPager> {
    Box::new(PublicPlaylist::new(id))
}

struct State {
    progress: MetadataProgress,
}
fn update(state: &Mutex<State>, change: impl FnOnce(&mut State)) -> Result<()> {
    let mut state = state
        .lock()
        .map_err(|_| Error::new("METADATA", "Metadata progress reporting failed."))?;
    change(&mut state);
    Ok(())
}
fn report(
    state: &Mutex<State>,
    reporter: &Option<MetadataReporter>,
    started: Instant,
) -> Result<()> {
    let mut snapshot = state
        .lock()
        .map_err(|_| Error::new("METADATA", "Metadata progress reporting failed."))?
        .progress
        .clone();
    snapshot.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    emit(reporter, Some(snapshot))
}
fn emit(reporter: &Option<MetadataReporter>, progress: Option<MetadataProgress>) -> Result<()> {
    if let Some(reporter) = reporter {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reporter(progress)))
            .map_err(|_| Error::new("CALLBACK", "Metadata progress reporting failed."))?;
    }
    Ok(())
}
pub fn metadata_status(progress: &MetadataProgress) -> String {
    let counts = progress
        .reported_tracks
        .map(|total| {
            progress.received_tracks.map_or_else(
                || format!(" · {total} tracks reported"),
                |received| format!(" · {received}/{total} entries received"),
            )
        })
        .unwrap_or_default();
    format!(
        "Spotify {} · {} · {:.0}s elapsed{counts}",
        progress.kind,
        progress.message,
        progress.elapsed_ms / 1000.0
    )
}

#[derive(Clone)]
pub struct SpotifyLoader {
    pub catalog_factory: CatalogFactory,
    pub timeout: Duration,
    pub pager_factory: PagerFactory,
}
impl SpotifyLoader {
    pub fn new() -> Self {
        Self {
            catalog_factory: Arc::new(|| Box::new(PublicCatalog(spotapi::SpotApiClient::new()))),
            timeout: Duration::from_secs(240),
            pager_factory: Arc::new(native_playlist_pager),
        }
    }
    pub async fn load(
        &self,
        url: &str,
        kind: &str,
        track_list: Option<&Path>,
        cancel: CancellationToken,
        reporter: Option<MetadataReporter>,
    ) -> Result<ResolvedInput> {
        if cancel.is_cancelled() {
            return Err(Error::cancelled());
        }
        let started = Instant::now();
        let state = Arc::new(Mutex::new(State {
            progress: MetadataProgress {
                provider: "spotify".into(),
                kind: kind.into(),
                stage: "starting".into(),
                message: "Starting public metadata".into(),
                ..MetadataProgress::default()
            },
        }));
        report(&state, &reporter, started)?;
        let provider_cancel = cancel.child_token();
        let operation = self.metadata(
            url,
            kind,
            track_list,
            provider_cancel.clone(),
            state.clone(),
        );
        tokio::pin!(operation);
        let deadline = tokio::time::sleep(self.timeout);
        tokio::pin!(deadline);
        let mut heartbeat = tokio::time::interval(Duration::from_millis(500));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        heartbeat.tick().await;
        let mut interrupted = false;
        let mut result = loop {
            tokio::select! { biased;
                _ = cancel.cancelled() => { interrupted = true; break Err(Error::cancelled()); },
                _ = &mut deadline => { interrupted = true; break Err(Error::retryable("TIMEOUT", "The provider timed out. Check your connection and retry.")); },
                result = &mut operation => break result,
                _ = heartbeat.tick() => if let Err(error) = report(&state, &reporter, started) { interrupted = true; break Err(error); },
            }
        };
        if interrupted {
            provider_cancel.cancel();
        }
        if cancel.is_cancelled() {
            result = Err(Error::cancelled());
        }
        let (stage, message) = match &result {
            Ok(_) => ("complete", "Metadata ready for selection"),
            Err(error) if error.is_cancelled() => ("cancelled", "Metadata loading cancelled"),
            Err(_) => ("failed", "Metadata loading failed"),
        };
        let progress_result = update(&state, |state| {
            state.progress.stage = stage.into();
            state.progress.message = message.into();
        })
        .and_then(|_| report(&state, &reporter, started));
        let clear_result = emit(&reporter, None);
        if let Err(error) = result {
            if error.is_cancelled() {
                return Err(Error::cancelled());
            }
            return Err(Error {
                message: format!(
                    "Spotify {kind} metadata failed after {:.1}s [{}]: {}",
                    started.elapsed().as_secs_f64(),
                    error.code,
                    redact(&error.message),
                ),
                ..error
            });
        }
        progress_result?;
        clear_result?;
        result
    }
    async fn metadata(
        &self,
        url: &str,
        kind: &str,
        track_list: Option<&Path>,
        cancel: CancellationToken,
        state: Arc<Mutex<State>>,
    ) -> Result<ResolvedInput> {
        update(&state, |state| {
            state.progress.stage = "loading".into();
            state.progress.message = "Waiting for Spotify metadata".into();
        })?;
        if let Some(path) = track_list {
            let collection = spotify_track_list::load(url, path, |received, total| {
                update(&state, |state| {
                    state.progress.received_tracks = Some(received);
                    state.progress.reported_tracks = Some(total);
                    state.progress.message = "Reading the supplied track list".into();
                })
            })
            .await?;
            return Ok(ResolvedInput::Collection { collection });
        }
        if kind == "playlist" {
            let id = url
                .rsplit('/')
                .next()
                .ok_or_else(|| Error::new("UNSUPPORTED", "Use a Spotify playlist URL."))?;
            let mut pager = (self.pager_factory)(id);
            let mut pages = PlaylistPages::default();
            while !pages.complete() {
                if cancel.is_cancelled() {
                    return Err(Error::cancelled());
                }
                let offset = u32::try_from(pages.offset())
                    .map_err(|_| Error::new("OUTPUT_LIMIT", "Playlist is too large."))?;
                let response = tokio::select! { biased; _ = cancel.cancelled() => return Err(Error::cancelled()), response = pager.page(343, offset) => response? };
                let (received, total) = pages.accept(&response)?;
                update(&state, |state| {
                    state.progress.received_tracks = Some(received);
                    state.progress.reported_tracks = Some(total);
                    state.progress.message = "Reading playlist pages".into();
                })?;
            }
            update(&state, |state| {
                state.progress.stage = "validating".into();
                state.progress.message = "Checking metadata, counts and source order".into();
            })?;
            return Ok(ResolvedInput::Collection {
                collection: pages.finish(url)?,
            });
        }
        let id = url.rsplit('/').next().unwrap_or_default();
        let mut catalog = (self.catalog_factory)();
        let uri = format!("spotify:{kind}:{id}");
        if kind == "track" {
            let result = catalog
                .query("getTrack", serde_json::json!({"uri": uri}))
                .await?;
            let raw = &result["data"]["trackUnion"];
            let track = public_spotify_track(raw, &raw["albumOfTrack"])?
                .filter(|track| track.id == id)
                .ok_or_else(|| {
                    Error::new("UNAVAILABLE", "The requested Spotify track is unavailable.")
                })?;
            return Ok(ResolvedInput::Track { track });
        }
        let failure = || {
            Error::new(
                "INCOMPLETE_METADATA",
                "Spotify returned incomplete or inconsistent album metadata.",
            )
        };
        let mut offset = 0;
        let mut expected = None;
        let mut tracks = Vec::new();
        let mut unavailable = 0;
        let mut positions = std::collections::HashSet::new();
        loop {
            let response = catalog
                .query(
                    "getAlbum",
                    serde_json::json!({
                        "uri": uri, "locale": "", "offset": offset, "limit": 100
                    }),
                )
                .await?;
            let album = &response["data"]["albumUnion"];
            let page = &album["tracksV2"];
            if album["uri"].as_str().is_some_and(|actual| actual != uri)
                || page["pagingInfo"]["offset"]
                    .as_u64()
                    .is_some_and(|value| value != offset as u64)
            {
                return Err(failure());
            }
            let title = album["name"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(failure)?;
            let total = page["totalCount"]
                .as_u64()
                .filter(|total| (1..=10000).contains(total))
                .ok_or_else(failure)? as usize;
            let initial = expected.get_or_insert_with(|| (title.to_owned(), total));
            if initial.0 != title || initial.1 != total {
                return Err(failure());
            }
            let items = page["items"]
                .as_array()
                .filter(|items| !items.is_empty() && offset + items.len() <= total)
                .ok_or_else(failure)?;
            for entry in items {
                offset += 1;
                if let Some(mut track) = public_spotify_track(&entry["track"], album)? {
                    if let Some(number) = track.track_number
                        && !positions
                            .insert((track.disc_number.unwrap_or(1.0).to_bits(), number.to_bits()))
                    {
                        return Err(failure());
                    }
                    track.collection_position = Some(offset as f64);
                    tracks.push(track);
                } else {
                    unavailable += 1;
                }
            }
            update(&state, |state| {
                state.progress.received_tracks = Some(offset);
                state.progress.reported_tracks = Some(total);
                state.progress.message = "Reading album pages".into();
            })?;
            if offset == total {
                return Ok(ResolvedInput::Collection {
                    collection: Collection {
                        id: id.into(),
                        url: url.into(),
                        title: title.into(),
                        creator: spotify_artist_names(album),
                        kind: "album".into(),
                        tracks,
                        total_count: total,
                        unavailable_count: unavailable,
                    },
                });
            }
        }
    }
}

impl Default for SpotifyLoader {
    fn default() -> Self {
        Self::new()
    }
}
