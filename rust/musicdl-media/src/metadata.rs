use musicdl_core::{
    error::{Error, Result},
    safety::clean_text,
    types::{Collection, SourceInfo, Track},
};
use serde_json::{Value, json};
use std::collections::HashSet;

pub fn str(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(|value| clean_text(value).trim().to_string())
}
pub fn num(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| value.is_finite())
}
pub fn parse_json(value: &str) -> Result<Value> {
    serde_json::from_str(value).map_err(|_| {
        Error::new(
            "METADATA",
            "Provider returned invalid metadata. Update the tool with musicdl doctor instructions.",
        )
    })
}
fn count(value: &Value) -> Option<usize> {
    num(value)
        .filter(|number| {
            *number >= 0.0
                && *number <= 9_007_199_254_740_991.0
                && number.fract() == 0.0
                && *number <= usize::MAX as f64
        })
        .map(|value| value as usize)
}
pub(crate) fn youtube_id(value: &str) -> bool {
    value.len() == 11
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
fn release_date(value: String) -> String {
    if value.len() == 8 && value.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("{}-{}-{}", &value[..4], &value[4..6], &value[6..])
    } else {
        value
    }
}

pub fn yt_track(value: &Value, fallback_url: &str) -> Result<Track> {
    let id = str(&value["id"]);
    let title = str(&value["track"]).or_else(|| str(&value["title"]));
    let (Some(id), Some(title)) = (id, title) else {
        return Err(Error::new(
            "METADATA",
            "Track metadata is incomplete or the source is DRM protected.",
        ));
    };
    if value["has_drm"] == true {
        return Err(Error::new(
            "METADATA",
            "Track metadata is incomplete or the source is DRM protected.",
        ));
    }
    let extractor = str(&value["extractor_key"])
        .or_else(|| str(&value["extractor"]))
        .or_else(|| str(&value["ie_key"]))
        .unwrap_or_default();
    let is_youtube = extractor.to_ascii_lowercase().contains("youtube")
        || extractor.to_ascii_lowercase().contains("youtu.be")
        || (youtube_id(&id)
            && (fallback_url.contains("youtube.com") || fallback_url.contains("youtu.be")));
    let provider = if is_youtube { "youtube" } else { "ytdlp" };
    let url = if is_youtube {
        format!("https://www.youtube.com/watch?v={id}")
    } else {
        str(&value["webpage_url"])
            .or_else(|| str(&value["original_url"]))
            .or_else(|| str(&value["url"]).filter(|value| value.starts_with("http")))
            .unwrap_or_else(|| fallback_url.to_string())
    };
    let key = if is_youtube {
        format!("youtube:{id}")
    } else {
        let host = url::Url::parse(&url)
            .map_err(|_| Error::new("METADATA", "Provider returned an invalid track URL."))?
            .host_str()
            .unwrap_or_default()
            .to_string();
        format!(
            "ytdlp:{}:{id}",
            str(&value["extractor_key"]).unwrap_or(host)
        )
    };
    let format = value["requested_downloads"]
        .as_array()
        .and_then(|values| values.first())
        .unwrap_or(&Value::Null);
    let extension = str(&format["ext"]).or_else(|| str(&value["ext"]));
    let codec = str(&format["acodec"]).or_else(|| str(&value["acodec"]));
    let lossless = codec.as_ref().map(|value| {
        ["flac", "alac", "wavpack", "ape", "pcm_"]
            .iter()
            .any(|prefix| value.to_ascii_lowercase().starts_with(prefix))
    });
    let artwork_url = str(&value["thumbnail"]).or_else(|| {
        value["thumbnails"]
            .as_array()
            .and_then(|values| values.last())
            .and_then(|value| str(&value["url"]))
    });
    Ok(Track {
        key,
        id,
        provider: provider.into(),
        url,
        title,
        artist: str(&value["artist"])
            .or_else(|| str(&value["creator"]))
            .or_else(|| str(&value["uploader"]))
            .or_else(|| str(&value["channel"])),
        album: str(&value["album"]),
        album_artist: str(&value["album_artist"]),
        release_date: str(&value["release_date"]).map(release_date),
        track_number: num(&value["track_number"]),
        disc_number: num(&value["disc_number"]),
        genre: str(&value["genre"]),
        duration: num(&value["duration"]),
        artwork_url,
        source: Some(SourceInfo {
            codec,
            extension,
            bitrate: num(&format["abr"]).or_else(|| num(&value["abr"])),
            lossless,
            ..SourceInfo::default()
        }),
        confidence: if str(&value["artist"]).is_some() || str(&value["track"]).is_some() {
            "provider"
        } else {
            "inferred"
        }
        .into(),
        ..Track::default()
    })
}

pub fn yt_collection(value: &Value, url: &str) -> Result<Collection> {
    let entries = value["entries"]
        .as_array()
        .ok_or_else(|| Error::new("METADATA", "Provider did not return collection metadata."))?;
    let mut tracks: Vec<Track> = Vec::new();
    let mut unavailable_count = 0;
    for entry in entries {
        let unavailable = entry.is_null()
            || ["private", "premium_only", "subscriber_only", "needs_auth"]
                .contains(&entry["availability"].as_str().unwrap_or_default())
            || str(&entry["title"]).is_some_and(|title| {
                ["[private video]", "[deleted video]", "[unavailable video]"]
                    .contains(&title.to_ascii_lowercase().as_str())
            });
        if unavailable {
            unavailable_count += 1;
            continue;
        }
        match yt_track(entry, url) {
            Ok(track) => {
                if !tracks.iter().any(|prior| prior.url == track.url) {
                    tracks.push(track);
                }
            }
            Err(_) => unavailable_count += 1,
        }
    }
    let location =
        url::Url::parse(url).map_err(|_| Error::new("METADATA", "Invalid collection URL."))?;
    let playlist_id = location
        .query_pairs()
        .find(|(key, _)| key == "list")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    let is_album = str(&value["album"]).is_some()
        || (location.host_str() == Some("music.youtube.com")
            && str(&value["id"])
                .unwrap_or(playlist_id)
                .starts_with("OLAK5uy"));
    let title = str(&value["album"])
        .or_else(|| str(&value["title"]))
        .unwrap_or_else(|| "Untitled collection".into());
    if is_album {
        for track in &mut tracks {
            if track.album.is_none() {
                track.album = Some(title.clone());
            }
        }
    }
    Ok(Collection {
        id: str(&value["id"]).unwrap_or_else(|| url.to_string()),
        url: url.to_string(),
        title,
        creator: str(&value["uploader"]).or_else(|| str(&value["channel"])),
        kind: if is_album { "album" } else { "playlist" }.into(),
        tracks,
        total_count: count(&value["playlist_count"])
            .or_else(|| count(&value["n_entries"]))
            .unwrap_or(entries.len()),
        unavailable_count,
    })
}

fn incomplete(detail: &str) -> Error {
    Error::new(
        "INCOMPLETE_METADATA",
        format!("Incomplete metadata: {detail}. Retry; no audio was queued."),
    )
}

pub(crate) fn spotify_artist_names(raw: &Value) -> Option<String> {
    let groups = if raw["artists"]["items"].is_array() {
        [&raw["artists"]["items"], &Value::Null]
    } else {
        [&raw["firstArtist"]["items"], &raw["otherArtists"]["items"]]
    };
    let names = groups
        .iter()
        .filter_map(|group| group.as_array())
        .flatten()
        .map(|artist| str(&artist["profile"]["name"]).or_else(|| str(&artist["name"])))
        .collect::<Option<Vec<_>>>()?;
    (!names.is_empty()).then(|| names.join(", "))
}

pub(crate) fn public_spotify_track(raw: &Value, album: &Value) -> Result<Option<Track>> {
    let failure = || incomplete("available Spotify track details are missing");
    if ["NotFound", "RestrictedContent", "Episode", "LocalTrack"]
        .contains(&raw["__typename"].as_str().unwrap_or_default())
        || raw["playability"]["playable"] == false
    {
        return Ok(None);
    }
    let id = str(&raw["uri"])
        .and_then(|uri| uri.strip_prefix("spotify:track:").map(String::from))
        .filter(|id| id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .ok_or_else(failure)?;
    let title = str(&raw["name"]).ok_or_else(failure)?;
    let artist = spotify_artist_names(raw).ok_or_else(failure)?;
    let album_name = str(&album["name"]);
    let duration = num(&raw["trackDuration"]["totalMilliseconds"])
        .or_else(|| num(&raw["duration"]["totalMilliseconds"]))
        .filter(|number| *number > 0.0)
        .ok_or_else(failure)?;
    let mut cover: Option<(f64, String)> = None;
    if let Some(sources) = album["coverArt"]["sources"].as_array() {
        for source in sources {
            if let Some(url) = str(&source["url"]) {
                let area =
                    num(&source["width"]).unwrap_or(0.0) * num(&source["height"]).unwrap_or(0.0);
                if cover.as_ref().is_none_or(|best| area > best.0) {
                    cover = Some((area, url));
                }
            }
        }
    }
    Ok(Some(Track {
        key: format!("spotify:{id}"),
        url: format!("https://open.spotify.com/track/{id}"),
        id,
        provider: "spotify".into(),
        title,
        artist: Some(artist),
        album: album_name,
        album_artist: spotify_artist_names(album),
        artwork_url: cover.map(|(_, url)| url),
        release_date: str(&album["date"]["isoString"])
            .map(|date| date.split('T').next().unwrap_or(&date).to_string()),
        duration: Some(duration / 1000.0),
        track_number: num(&raw["trackNumber"]),
        disc_number: num(&raw["discNumber"]),
        isrc: str(&raw["externalIds"]["isrc"]),
        confidence: "provider".into(),
        ..Track::default()
    }))
}

fn playlist_track(entry: &Value) -> Result<Option<Track>> {
    let raw = &entry["itemV3"]["data"];
    if raw.is_null() {
        let raw = &entry["itemV2"]["data"];
        return public_spotify_track(raw, &raw["albumOfTrack"]);
    }
    if raw["playability"]["playable"] == false
        || matches!(
            raw["entityTypeTrait"]["type"].as_str(),
            Some("EPISODE" | "LOCAL_TRACK")
        )
        || raw["uri"].as_str().is_some_and(|uri| {
            uri.starts_with("spotify:episode:") || uri.starts_with("spotify:local:")
        })
    {
        return Ok(None);
    }
    let identity = &raw["identityTrait"];
    let known = json!({
        "uri":raw["uri"], "name":identity["name"], "artists":identity["contributors"],
        "trackDuration":{"totalMilliseconds":num(&raw["consumptionExperienceTrait"]["duration"]["seconds"]).map(|seconds| seconds * 1000.0)}
    });
    let album = json!({
        "name":identity["contentHierarchyParent"]["identityTrait"]["name"],
        "coverArt":{"sources":raw["visualIdentityTrait"]["squareCoverImage"]["image"]["data"]["sources"]}
    });
    public_spotify_track(&known, &album)
}

pub fn spotify_playlist_batch(value: &Value, url: &str) -> Result<Collection> {
    let failure = || incomplete("playlist pages or available track details are missing");
    let total = count(&value["total"]).ok_or_else(failure)?;
    let entries = value["entries"].as_array().ok_or_else(failure)?;
    if value["schema"] != "musicdl-spotify-playlist-v1"
        || value["complete"] != true
        || entries.len() != total
    {
        return Err(failure());
    }
    let mut tracks = Vec::new();
    let mut unavailable_count = 0;
    for (index, entry) in entries.iter().enumerate() {
        let position = index + 1;
        let track = playlist_track(entry).map_err(|_| {
            incomplete(&format!(
                "invalid track metadata at playlist entry {position} of {total}"
            ))
        })?;
        if let Some(mut track) = track {
            track.collection_position = Some(position as f64);
            tracks.push(track);
        } else {
            unavailable_count += 1;
        }
    }
    Ok(Collection {
        id: url.rsplit('/').next().unwrap_or(url).into(),
        url: url.into(),
        title: str(&value["name"]).unwrap_or_else(|| "Spotify playlist".into()),
        creator: str(&value["creator"]),
        kind: "playlist".into(),
        tracks,
        total_count: total,
        unavailable_count,
    })
}

/// Strict collection accumulator over raw public metadata pages. No audio is queued here.
#[derive(Default)]
pub struct PlaylistPages {
    entries: Vec<Value>,
    occurrence_ids: HashSet<String>,
    total: Option<usize>,
    revision: Value,
    uri: Value,
    name: Value,
    creator: Value,
    bytes: usize,
}

impl PlaylistPages {
    pub fn offset(&self) -> usize {
        self.entries.len()
    }
    pub fn complete(&self) -> bool {
        self.total == Some(self.entries.len())
    }
    pub fn accept(&mut self, response: &Value) -> Result<(usize, usize)> {
        let playlist = &response["data"]["playlistV2"];
        let content = &playlist["content"];
        if !content.is_object() {
            return Err(Error::new(
                "UNAVAILABLE",
                "Playlist unavailable or not publicly accessible.",
            ));
        }
        let total = count(&content["totalCount"])
            .ok_or_else(|| incomplete("missing page count or entries"))?;
        let page = content["items"]
            .as_array()
            .ok_or_else(|| incomplete("missing page count or entries"))?;
        if self.total.is_some()
            && (self.total != Some(total)
                || self.revision != playlist["revisionId"]
                || self.uri != playlist["uri"])
        {
            return Err(incomplete("playlist changed during pagination; retry"));
        }
        let start = self.offset();
        let end = start.saturating_add(page.len());
        let paging = &content["pagingInfo"];
        let offset = &paging["offset"];
        if (start != 0 || !offset.is_null()) && count(offset) != Some(start) {
            return Err(incomplete("provider returned the wrong page"));
        }
        if end > total || (page.is_empty() && start < total) {
            return Err(incomplete("truncated or inconsistent playlist page"));
        }
        if let Some(next) = paging.get("nextOffset") {
            let expected = (end < total).then_some(end);
            if count(next) != expected || (expected.is_none() && !next.is_null()) {
                return Err(incomplete("provider gave an inconsistent next page offset"));
            }
        }
        if (start != 0 || end < total) && str(&playlist["revisionId"]).is_none() {
            return Err(incomplete(
                "provider did not identify the playlist revision",
            ));
        }
        let bytes = self
            .bytes
            .saturating_add(serde_json::to_vec(response)?.len());
        if bytes > 32 * 1024 * 1024 {
            return Err(Error::new(
                "OUTPUT_LIMIT",
                "Metadata exceeds 32 MB. Resolve smaller collections separately.",
            ));
        }
        let mut occurrences = HashSet::new();
        for entry in page {
            if let Some(uid) = entry["uid"].as_str().filter(|uid| !uid.is_empty())
                && (self.occurrence_ids.contains(uid) || !occurrences.insert(uid.to_owned()))
            {
                return Err(incomplete("provider repeated a playlist occurrence"));
            }
        }
        if self.total.is_none() {
            self.total = Some(total);
            self.revision = playlist["revisionId"].clone();
            self.uri = playlist["uri"].clone();
            self.name = playlist["name"].clone();
            self.creator = playlist["ownerV2"]["data"]["name"].clone();
        }
        self.bytes = bytes;
        self.occurrence_ids.extend(occurrences);
        self.entries.extend(page.iter().cloned());
        Ok((self.entries.len(), total))
    }
    pub fn finish(self, url: &str) -> Result<Collection> {
        if !self.complete() {
            return Err(incomplete("playlist pages are missing"));
        }
        if let Some(uri) = self.uri.as_str()
            && uri.strip_prefix("spotify:playlist:") != url.rsplit('/').next()
        {
            return Err(incomplete(
                "provider returned metadata for a different playlist",
            ));
        }
        spotify_playlist_batch(
            &json!({"schema":"musicdl-spotify-playlist-v1","complete":true,"total":self.total,"name":self.name,"creator":self.creator,"entries":self.entries}),
            url,
        )
    }
}
