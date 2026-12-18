use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};

use crate::{
    metadata::{parse_json, yt_collection, yt_track},
    process::{RunOptions, Runner},
    runtime::ProviderRuntime,
    spotify::{CatalogFactory, MetadataReporter, PagerFactory, SpotifyLoader},
    ytdlp::{with_deno, yt_base_args, yt_metadata_args},
};
use musicdl_core::{
    error::{Error, Result},
    prompts::{Choice, PromptPort},
    safety::validate_url,
    types::{Collection, ResolvedInput, Selection, SelectionFlags, Tools, Track},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Resolver {
    runner: Arc<dyn Runner>,
    tools: Tools,
    allow_local: bool,
    spotify: SpotifyLoader,
}
impl Resolver {
    pub fn new(runner: Arc<dyn Runner>, tools: Tools, allow_local: bool) -> Self {
        Self {
            spotify: SpotifyLoader::new(),
            runner,
            tools,
            allow_local,
        }
    }
    pub fn with_playlist_pager(mut self, factory: PagerFactory) -> Self {
        self.spotify.pager_factory = factory;
        self
    }
    pub fn with_spotify_catalog(mut self, factory: CatalogFactory) -> Self {
        self.spotify.catalog_factory = factory;
        self
    }
    pub fn with_metadata_timeout(mut self, timeout: Duration) -> Self {
        self.spotify.timeout = timeout;
        self
    }
    pub async fn resolve(
        &self,
        input: &str,
        cancel: CancellationToken,
        report: Option<MetadataReporter>,
    ) -> Result<ResolvedInput> {
        self.resolve_with_track_list(input, None, cancel, report)
            .await
    }
    pub async fn resolve_with_track_list(
        &self,
        input: &str,
        spotify_track_list: Option<&Path>,
        cancel: CancellationToken,
        report: Option<MetadataReporter>,
    ) -> Result<ResolvedInput> {
        let url = validate_url(input.trim(), self.allow_local)?;
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        if host == "open.spotify.com" {
            return self.spotify(&url, spotify_track_list, cancel, report).await;
        }
        if spotify_track_list.is_some() {
            return Err(track_list_url_error());
        }
        if ["spotify.link", "spoti.fi"].contains(&host.as_str()) {
            return Err(Error::new(
                "UNSUPPORTED",
                "Paste the full open.spotify.com track, album or playlist URL.",
            ));
        }
        let youtube = [
            "youtube.com",
            "www.youtube.com",
            "music.youtube.com",
            "m.youtube.com",
            "youtu.be",
        ]
        .contains(&host.as_str());
        let selected_video = youtube
            && (host == "youtu.be"
                || url.query_pairs().any(|(key, _)| key == "v")
                || ["/shorts/", "/embed/", "/live/"]
                    .iter()
                    .any(|prefix| url.path().starts_with(prefix)));
        let playlist = if youtube {
            url.query_pairs()
                .find(|(key, _)| key == "list")
                .map(|(_, value)| value.into_owned())
        } else {
            None
        };
        let explicit_collection =
            youtube && !selected_video && playlist.as_ref().is_some_and(|value| !value.is_empty());
        let runtime = ProviderRuntime::discover(&self.tools);
        let response = self
            .runner
            .run(
                &runtime.tools.ytdlp,
                &with_deno(
                    yt_metadata_args(url.as_str(), explicit_collection),
                    &runtime.deno,
                ),
                RunOptions {
                    cancel,
                    path_prepend: runtime.path_prepend,
                    public_ytdlp: !self.allow_local,
                    ..RunOptions::default()
                },
            )
            .await?;
        let data = parse_json(&response.stdout)?;
        if data["entries"].is_array() {
            return Ok(ResolvedInput::Collection {
                collection: yt_collection(&data, url.as_str())?,
            });
        }
        let track = yt_track(&data, url.as_str())?;
        if selected_video
            && track.provider == "youtube"
            && let Some(playlist) = playlist.filter(|value| !value.is_empty())
        {
            let mut collection_url = url::Url::parse(if host == "music.youtube.com" {
                "https://music.youtube.com/playlist"
            } else {
                "https://www.youtube.com/playlist"
            })
            .map_err(|_| Error::new("METADATA", "Invalid playlist context."))?;
            collection_url
                .query_pairs_mut()
                .append_pair("list", &playlist);
            return Ok(ResolvedInput::Context {
                track,
                collection_url: collection_url.to_string(),
            });
        }
        Ok(ResolvedInput::Track { track })
    }
    pub async fn collection(&self, input: &str, cancel: CancellationToken) -> Result<Collection> {
        let validated = validate_url(input, self.allow_local)?;
        if validated.host_str() == Some("open.spotify.com") {
            return match self.spotify(&validated, None, cancel, None).await? {
                ResolvedInput::Collection { collection } => Ok(collection),
                _ => Err(Error::new(
                    "SELECTION",
                    "This Spotify URL is not a collection.",
                )),
            };
        }
        let runtime = ProviderRuntime::discover(&self.tools);
        let result = self
            .runner
            .run(
                &runtime.tools.ytdlp,
                &with_deno(yt_metadata_args(input, true), &runtime.deno),
                RunOptions {
                    cancel,
                    path_prepend: runtime.path_prepend,
                    public_ytdlp: !self.allow_local,
                    ..RunOptions::default()
                },
            )
            .await?;
        yt_collection(&parse_json(&result.stdout)?, input)
    }
    pub async fn search(&self, query: &str, cancel: CancellationToken) -> Result<Vec<Track>> {
        if query.trim().is_empty()
            || query.encode_utf16().count() > 500
            || query.chars().any(|ch| ch <= '\u{001f}')
        {
            return Err(Error::new(
                "INVALID_QUERY",
                "Enter a song title and artist (up to 500 characters).",
            ));
        }
        let runtime = ProviderRuntime::discover(&self.tools);
        let mut args = with_deno(yt_base_args(), &runtime.deno);
        args.extend([
            "--flat-playlist".into(),
            "--dump-single-json".into(),
            "--".into(),
            format!("ytsearch10:{}", query.trim()),
        ]);
        let result = self
            .runner
            .run(
                &runtime.tools.ytdlp,
                &args,
                RunOptions {
                    cancel,
                    timeout: std::time::Duration::from_secs(60),
                    path_prepend: runtime.path_prepend,
                    public_ytdlp: !self.allow_local,
                    ..RunOptions::default()
                },
            )
            .await?;
        let data = parse_json(&result.stdout)?;
        let entries = data["entries"]
            .as_array()
            .ok_or_else(|| Error::new("METADATA", "Search returned invalid metadata."))?;
        entries
            .iter()
            .filter(|entry| {
                entry["id"]
                    .as_str()
                    .is_some_and(crate::metadata::youtube_id)
            })
            .map(|entry| {
                let mut value = entry.as_object().cloned().unwrap_or_default();
                value.insert("extractor_key".into(), "Youtube".into());
                yt_track(&value.into(), "https://www.youtube.com")
            })
            .collect()
    }
    pub async fn match_spotify_audio(
        &self,
        track: &Track,
        cancel: CancellationToken,
    ) -> Result<Track> {
        let result = self.assess_spotify_audio(track, cancel).await?;
        result.track.ok_or_else(|| Error::new(
            "NO_MATCH", format!("No reliable YouTube match found ({}%). Check the track title and artist or paste the correct YouTube URL.", result.confidence),
        ))
    }

    pub async fn assess_spotify_audio(
        &self,
        track: &Track,
        cancel: CancellationToken,
    ) -> Result<crate::ytdlp::SpotifyMatch> {
        let query = musicdl_core::safety::clean_text(&format!(
            "{} {}",
            track.artist.as_deref().unwrap_or_default(),
            track.title
        ));
        let query: String = query.chars().take(250).collect();
        let candidates = self.search(&query, cancel).await?;
        Ok(crate::ytdlp::select_spotify_match(track, candidates))
    }

    async fn spotify(
        &self,
        url: &url::Url,
        spotify_track_list: Option<&Path>,
        cancel: CancellationToken,
        report: Option<MetadataReporter>,
    ) -> Result<ResolvedInput> {
        let pattern =
            regex::Regex::new(r"^/(?:intl-[a-z]+/)?(track|album|playlist)/([a-zA-Z0-9]{22})/?$")
                .map_err(|_| {
                    Error::new("UNSUPPORTED", "Use a Spotify track, album or playlist URL.")
                })?;
        let captures = pattern.captures(url.path()).ok_or_else(|| {
            Error::new("UNSUPPORTED", "Use a Spotify track, album or playlist URL.")
        })?;
        let kind = captures.get(1).map_or("", |value| value.as_str());
        let id = captures.get(2).map_or("", |value| value.as_str());
        if spotify_track_list.is_some() && kind != "playlist" {
            return Err(track_list_url_error());
        }
        self.spotify
            .load(
                &format!("https://open.spotify.com/{kind}/{id}"),
                kind,
                spotify_track_list,
                cancel,
                report,
            )
            .await
    }
}

fn track_list_url_error() -> Error {
    Error::new(
        "INVALID_INPUT",
        "Use --spotify-track-list with a Spotify playlist URL.",
    )
}

fn choices(values: &[(&str, &str)]) -> Vec<Choice> {
    values
        .iter()
        .map(|(value, label)| Choice {
            value: (*value).into(),
            label: (*label).into(),
            hint: None,
        })
        .collect()
}
pub async fn select_tracks(
    resolver: &Resolver,
    result: ResolvedInput,
    flags: SelectionFlags,
    prompts: &dyn PromptPort,
    cancel: CancellationToken,
) -> Result<Selection> {
    if cancel.is_cancelled() {
        return Err(Error::cancelled());
    }
    if flags.single && flags.playlist {
        return Err(Error::new(
            "SELECTION",
            "--single and --playlist cannot be used together.",
        ));
    }
    let collection = match result {
        ResolvedInput::Track { track } => {
            return Ok(Selection {
                tracks: vec![track],
                collection: None,
            });
        }
        ResolvedInput::Context {
            track,
            collection_url,
        } => {
            let choice = if flags.single {
                "single".into()
            } else if flags.playlist {
                "all".into()
            } else {
                if !prompts.interactive() {
                    return Err(Error::new(
                        "SELECTION",
                        "This video has playlist context. Use --single or --playlist explicitly.",
                    ));
                }
                let mut options = choices(&[
                    ("single", "Download this song only"),
                    ("all", "Download the entire playlist"),
                    ("select", "Select specific songs from the playlist"),
                    ("cancel", "Cancel"),
                ]);
                options[0].hint = Some("default".into());
                prompts
                    .select(
                        &format!(
                            "“{}” belongs to a playlist. What would you like?",
                            track.title
                        ),
                        &options,
                        Some("single"),
                    )
                    .await?
            };
            if choice == "cancel" {
                return Ok(Selection::default());
            }
            if choice == "single" {
                return Ok(Selection {
                    tracks: vec![track],
                    collection: None,
                });
            }
            let collection = resolver.collection(&collection_url, cancel).await?;
            return choose_collection(collection, choice == "select", prompts).await;
        }
        ResolvedInput::Collection { collection } => collection,
    };
    if flags.single {
        return Err(Error::new(
            "SELECTION",
            "This URL is a collection. Paste a track URL to use --single.",
        ));
    }
    if collection
        .tracks
        .first()
        .is_some_and(Track::is_spotify_text_entry)
    {
        let without_duration = collection
            .tracks
            .iter()
            .filter(|track| track.duration.is_none())
            .count();
        prompts.note(&format!(
            "Missing duration on {without_duration} of {} tracks in the supplied text list.",
            collection.total_count
        ));
    }
    if !flags.playlist && !flags.yes {
        if !prompts.interactive() {
            return Err(Error::new(
                "SELECTION",
                "Collection preview requires a terminal. Use --playlist to select all tracks.",
            ));
        }
        preview(&collection, prompts);
        let choice = prompts
            .select(
                &format!(
                    "{} · {} available tracks",
                    collection.title,
                    collection.tracks.len()
                ),
                &choices(&[
                    ("all", "Download the entire collection"),
                    ("select", "Select individual tracks"),
                    ("cancel", "Cancel"),
                ]),
                None,
            )
            .await?;
        if choice == "cancel" {
            return Ok(Selection::default());
        }
        return choose_collection(collection, choice == "select", prompts).await;
    }
    choose_collection(collection, false, prompts).await
}
fn preview(collection: &Collection, prompts: &dyn PromptPort) {
    let tracks = collection
        .tracks
        .iter()
        .take(12)
        .enumerate()
        .map(|(index, track)| {
            format!(
                "{:.0}. {}{}",
                track.collection_position.unwrap_or((index + 1) as f64),
                track.title,
                track
                    .artist
                    .as_ref()
                    .map(|artist| format!(" — {artist}"))
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    prompts.note(&format!(
        "{}{} · {} tracks\n{tracks}{}{}",
        collection.title,
        collection
            .creator
            .as_ref()
            .map(|creator| format!(" · {creator}"))
            .unwrap_or_default(),
        collection.total_count,
        if collection.tracks.len() > 12 {
            "\n… select tracks to browse the full list"
        } else {
            ""
        },
        if collection.unavailable_count > 0 {
            format!(
                "\n{} unavailable entries excluded.",
                collection.unavailable_count
            )
        } else {
            String::new()
        }
    ));
}
async fn choose_collection(
    collection: Collection,
    select: bool,
    prompts: &dyn PromptPort,
) -> Result<Selection> {
    if collection.tracks.is_empty() {
        return Err(Error::new(
            "UNAVAILABLE",
            "No accessible tracks in this collection.",
        ));
    }
    if !select {
        preview(&collection, prompts);
        return Ok(Selection {
            tracks: collection.tracks.clone(),
            collection: Some(collection),
        });
    }
    let options: Vec<_> = collection
        .tracks
        .iter()
        .enumerate()
        .map(|(index, track)| Choice {
            value: index.to_string(),
            label: format!(
                "{:.0}. {}{}",
                track.collection_position.unwrap_or((index + 1) as f64),
                track.title,
                track
                    .artist
                    .as_ref()
                    .map(|artist| format!(" — {artist}"))
                    .unwrap_or_default()
            ),
            hint: None,
        })
        .collect();
    let positions: HashSet<_> = prompts
        .multiselect(
            "Select tracks (Space toggles, Enter confirms)",
            &options,
            &[],
        )
        .await?
        .into_iter()
        .filter_map(|value| value.parse::<usize>().ok())
        .collect();
    Ok(Selection {
        tracks: collection
            .tracks
            .iter()
            .enumerate()
            .filter(|(index, _)| positions.contains(index))
            .map(|(_, track)| track.clone())
            .collect(),
        collection: Some(collection),
    })
}
