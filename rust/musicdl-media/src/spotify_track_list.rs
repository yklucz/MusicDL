//! Resolve a supplied Spotify link list or create a selection from local track metadata.
use crate::{
    metadata::{public_spotify_track, str as metadata_text},
    spotify_page,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{StreamExt, stream};
use musicdl_core::{
    error::{Error, Result},
    safety::{clean_text, validate_url},
    types::{Collection, Track},
};
use serde_json::Value;
use std::{future::Future, path::Path};
use tokio::io::AsyncReadExt;

const MAX_BYTES: u64 = 1024 * 1024;

fn incomplete(message: impl std::fmt::Display) -> Error {
    Error::new(
        "INCOMPLETE_METADATA",
        format!("{message} No tracks were queued for this request."),
    )
}

fn list_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim()))
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
}

fn track_links(text: &str) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for (line, link) in list_lines(text) {
        let invalid = || {
            incomplete(format!(
                "Expected a Spotify track link on line {line} of the supplied list."
            ))
        };
        let url = validate_url(link, false).map_err(|_| invalid())?;
        let id = url
            .path()
            .trim_end_matches('/')
            .strip_prefix("/track/")
            .filter(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
            .filter(|_| {
                url.scheme() == "https"
                    && url.host_str() == Some("open.spotify.com")
                    && url.port().is_none()
            })
            .ok_or_else(invalid)?;
        ids.push(id.to_owned());
    }
    if ids.is_empty() {
        return Err(incomplete("The Spotify track list is empty."));
    }
    Ok(ids)
}

fn is_http_link(line: &str) -> bool {
    !line.contains(" - ")
        && line.split_once(':').is_some_and(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        })
}

fn duration_seconds(value: &str) -> Option<u32> {
    let (minutes, seconds) = value.trim().split_once(':')?;
    if seconds.len() != 2
        || !minutes
            .bytes()
            .chain(seconds.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let minutes = minutes.parse::<u32>().ok()?;
    let seconds = seconds
        .parse::<u32>()
        .ok()
        .filter(|seconds| *seconds < 60)?;
    minutes
        .checked_mul(60)?
        .checked_add(seconds)
        .filter(|value| *value > 0)
}

fn text_fields(line: &str) -> Option<(String, String, Option<u32>, Option<&str>)> {
    let mut fields = line.splitn(3, " | ");
    let name = fields.next()?;
    let (name, duration, album) = match (fields.next(), fields.next()) {
        (Some(value), Some(album)) => {
            let album = album.trim();
            if name.contains('|') || album.is_empty() {
                return None;
            }
            let duration = if value.trim().is_empty() {
                None
            } else {
                Some(duration_seconds(value)?)
            };
            (name, duration, Some(album))
        }
        // Older duration-only rows also allow a pipe without surrounding spaces.
        _ => match line.split_once('|') {
            Some((name, value)) => (name, Some(duration_seconds(value)?), None),
            None => (line, None, None),
        },
    };
    let (artist, title) = name.split_once(" - ")?;
    let artist = clean_text(artist.trim());
    let title = clean_text(title.trim());
    if artist.trim().is_empty() || title.trim().is_empty() {
        return None;
    }
    Some((artist, title, duration, album))
}

fn text_selection(url: &str, file: &Path, text: &str) -> Result<Collection> {
    let tracks = list_lines(text)
        .enumerate()
        .map(|(index, (number, line))| {
            let (artist, title, duration, album) = text_fields(line).ok_or_else(|| {
                incomplete(format!(
                    "Invalid track on line {number}. Use Artist - Title, Artist - Title | m:ss, or Artist - Title | m:ss | Album."
                ))
            })?;
            // A stable local identity keeps the same file entry recognizable on reruns.
            let id = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(&artist, &title, duration))?);
            Ok(Track {
                key: format!("{}{id}", Track::SPOTIFY_TEXT_KEY_PREFIX),
                id,
                provider: "spotify".into(),
                url: url.into(),
                title,
                artist: Some(artist),
                album: album.map(str::to_owned),
                duration: duration.map(f64::from),
                collection_position: Some((index + 1) as f64),
                confidence: "manual".into(),
                ..Track::default()
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let title = file
        .file_stem()
        .and_then(|name| name.to_str())
        .map(clean_text)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Spotify track list".into());
    Ok(Collection {
        id: url.rsplit('/').next().unwrap_or_default().into(),
        url: url.into(),
        title,
        kind: "playlist".into(),
        total_count: tracks.len(),
        tracks,
        ..Collection::default()
    })
}

#[derive(PartialEq, Eq)]
struct Preview {
    title: String,
    creator: Option<String>,
    revision: Option<String>,
    visible_entries: usize,
}

fn preview(page: &Value, ids: &[String]) -> Result<Preview> {
    let missing = || incomplete("Spotify did not provide a playlist count and preview.");
    let content = &page["content"];
    let total = content["totalCount"].as_u64().ok_or_else(missing)?;
    if total != ids.len() as u64 {
        return Err(incomplete(format!(
            "Spotify reports {total} playlist entries, but the supplied list contains {}.",
            ids.len()
        )));
    }
    let entries = content["items"]
        .as_array()
        .filter(|entries| !entries.is_empty() && entries.len() <= ids.len())
        .ok_or_else(missing)?;
    if !content["pagingInfo"]["offset"].is_null()
        && content["pagingInfo"]["offset"].as_u64() != Some(0)
    {
        return Err(missing());
    }
    for (position, (entry, id)) in entries.iter().zip(ids).enumerate() {
        let uri = entry["itemV3"]["data"]["uri"]
            .as_str()
            .or_else(|| entry["itemV2"]["data"]["uri"].as_str());
        if uri.and_then(|uri| uri.strip_prefix("spotify:track:")) != Some(id) {
            return Err(incomplete(format!(
                "The supplied track list differs from Spotify at position {}.",
                position + 1
            )));
        }
    }
    Ok(Preview {
        title: metadata_text(&page["name"]).ok_or_else(missing)?,
        creator: metadata_text(&page["ownerV2"]["data"]["name"]),
        revision: metadata_text(&page["revisionId"]),
        visible_entries: entries.len(),
    })
}

pub(crate) async fn load(
    url: &str,
    file: &Path,
    mut progress: impl FnMut(usize, usize) -> Result<()>,
) -> Result<Collection> {
    if !tokio::fs::metadata(file).await?.is_file() {
        return Err(Error::new(
            "INPUT",
            "Use a regular file for the Spotify track list.",
        ));
    }
    let mut data = Vec::new();
    tokio::fs::File::open(file)
        .await?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() as u64 > MAX_BYTES {
        return Err(Error::new(
            "OUTPUT_LIMIT",
            "The Spotify track list exceeds 1 MB.",
        ));
    }
    let text = std::str::from_utf8(&data)
        .map_err(|_| incomplete("Use UTF-8 for the Spotify track list."))?;
    let (_, first) = list_lines(text)
        .next()
        .ok_or_else(|| incomplete("The Spotify track list is empty."))?;
    if !is_http_link(first) {
        let selection = text_selection(url, file, text)?;
        progress(selection.total_count, selection.total_count)?;
        return Ok(selection);
    }
    resolve(
        url,
        track_links(text)?,
        |kind, id| async move { spotify_page::read(kind, &id).await },
        progress,
    )
    .await
}

async fn resolve<ReadPage: Future<Output = Result<Value>>>(
    url: &str,
    ids: Vec<String>,
    read: impl Fn(&'static str, String) -> ReadPage,
    mut progress: impl FnMut(usize, usize) -> Result<()>,
) -> Result<Collection> {
    let id = url.rsplit('/').next().unwrap_or_default().to_owned();
    let first = preview(&read("playlist", id.clone()).await?, &ids)?;
    let total = ids.len();
    progress(0, total)?;

    // Preserve file order even when later requests finish first.
    let mut pages = stream::iter(ids.iter().cloned())
        .map(|track_id| {
            let request = read("track", track_id.clone());
            async move { (track_id, request.await) }
        })
        .buffered(4);
    let mut tracks = Vec::with_capacity(total);
    let mut unavailable_count = 0;
    let mut received = 0;
    while let Some((track_id, raw)) = pages.next().await {
        received += 1;
        let missing = || {
            incomplete(format!(
                "Could not verify Spotify track metadata at position {received} of {total}."
            ))
        };
        let raw = raw.map_err(|error| Error {
            retryable: error.retryable,
            ..missing()
        })?;
        if raw["uri"]
            .as_str()
            .and_then(|uri| uri.strip_prefix("spotify:track:"))
            != Some(track_id.as_str())
        {
            return Err(missing());
        }
        match public_spotify_track(&raw, &raw["albumOfTrack"]).map_err(|_| missing())? {
            Some(mut track) => {
                track.collection_position = Some(received as f64);
                tracks.push(track);
            }
            None => unavailable_count += 1,
        }
        progress(received, total)?;
    }

    if preview(&read("playlist", id.clone()).await?, &ids)? != first {
        return Err(incomplete(
            "The Spotify playlist changed while reading the track list.",
        ));
    }
    Ok(Collection {
        id,
        url: url.into(),
        title: first.title,
        creator: first.creator,
        kind: "playlist".into(),
        tracks,
        total_count: total,
        unavailable_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PLAYLIST: &str = "https://open.spotify.com/playlist/abcdefghijklmnopqrstuv";

    fn track(position: usize) -> String {
        format!("{position:022}")
    }

    fn playlist(total: usize) -> Value {
        json!({
            "name":"Shoegaze",
            "revisionId":"snapshot",
            "content":{
                "totalCount":total,
                "items":(1..=total.min(30))
                    .map(|position| json!({"itemV3":{"data":{
                        "uri":format!("spotify:track:{}", track(position))
                    }}}))
                    .collect::<Vec<_>>()
            }
        })
    }

    #[test]
    fn requires_public_links_and_agreement_with_spotify_preview() {
        let first = track(1);
        assert_eq!(
            track_links(&format!(
                "\u{feff}https://open.spotify.com/track/{first}?si=test\r\n\r\n"
            ))
            .unwrap(),
            [first]
        );
        for link in [
            "http://open.spotify.com/track/1234567890123456789012",
            "https://open.spotify.com.example/track/1234567890123456789012",
            "https://open.spotify.com/playlist/1234567890123456789012",
            "https://user@open.spotify.com/track/1234567890123456789012",
        ] {
            assert!(track_links(link).is_err());
        }
        let mut ids: Vec<_> = (1..=155).map(track).collect();
        let page = playlist(156);
        assert!(preview(&page, &ids).err().unwrap().message.contains("155"));
        ids.push(track(156));
        assert!(preview(&page, &ids).is_ok());
        ids.swap(28, 29);
        assert!(preview(&page, &ids).err().unwrap().message.contains("29"));
    }

    #[tokio::test]
    async fn reads_artist_title_rows_in_order_with_optional_durations() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("Night songs.txt");
        tokio::fs::write(
            &path,
            "\u{feff}# Notes\r\n\r\nMúm - We Have a Map of the Piano | 5:19\r\nArtist - Song - Reprise\r\nArtist - Song - Reprise\r\n",
        )
        .await?;
        let mut progress = Vec::new();
        let selection = load(PLAYLIST, &path, |received, total| {
            progress.push((received, total));
            Ok(())
        })
        .await?;

        assert_eq!(selection.title, "Night songs");
        assert_eq!(selection.total_count, 3);
        assert_eq!(selection.tracks[0].artist.as_deref(), Some("Múm"));
        assert_eq!(selection.tracks[0].duration, Some(319.0));
        assert_eq!(selection.tracks[0].album, None);
        assert_eq!(selection.tracks[1].title, "Song - Reprise");
        assert_eq!(selection.tracks[1].duration, None);
        assert_eq!(selection.tracks[1].album, None);
        assert_eq!(selection.tracks[1].key, selection.tracks[2].key);
        for (index, track) in selection.tracks.iter().enumerate() {
            assert!(track.is_spotify_text_entry());
            assert_eq!(track.collection_position, Some((index + 1) as f64));
        }
        assert_eq!(progress, [(3, 3)]);
        Ok(())
    }

    #[test]
    fn text_albums_are_optional_and_used_verbatim_for_metadata() -> Result<()> {
        use crate::audio::{AudioInfo, conversion_args};

        for (row, duration, album) in [
            ("Artist - Title", None, None),
            ("Artist - Title | 3:20", Some(200.0), None),
            ("Artist - Title|3:20", Some(200.0), None),
            ("Artist - Title | 3:20 | Album", Some(200.0), Some("Album")),
            ("Artist - Title |  | Album", None, Some("Album")),
            (
                "Artist - Title | 3:20 |  Álbum | Disc 2  ",
                Some(200.0),
                Some("Álbum | Disc 2"),
            ),
        ] {
            let selection = text_selection(PLAYLIST, Path::new("tracks.txt"), row)?;
            let track = &selection.tracks[0];
            assert_eq!(track.artist.as_deref(), Some("Artist"), "{row}");
            assert_eq!(track.title, "Title", "{row}");
            assert_eq!(track.duration, duration, "{row}");
            assert_eq!(track.album.as_deref(), album, "{row}");
            let args = conversion_args(
                "source.webm",
                "output.mp3",
                "mp3",
                &AudioInfo::default(),
                track,
                None,
            )?;
            let album_arg = args
                .windows(2)
                .filter(|pair| pair[0] == "-metadata")
                .find_map(|pair| pair[1].strip_prefix("album="));
            assert_eq!(album_arg, album, "{row}");
        }
        Ok(())
    }

    #[test]
    fn empty_album_reports_the_line_number_and_rejects_the_whole_list() {
        for row in ["Artist - Title | 3:20 |", "Artist - Title |  |   "] {
            let input = format!("# Notes\nArtist - First track\n\n{row}\n");
            let error = text_selection(PLAYLIST, Path::new("tracks.txt"), &input).unwrap_err();
            assert_eq!(error.code, "INCOMPLETE_METADATA");
            assert!(error.message.contains("line 4"));
            assert!(error.message.contains("No tracks were queued"));
        }
    }

    #[tokio::test]
    async fn text_list_album_tags_round_trip_in_mp3() -> Result<()> {
        use crate::{
            audio::{AudioProcessor, TuneOptions},
            process::{ProcessRunner, RunOptions, Runner},
        };
        use musicdl_core::types::{AudioTuning, Tools};
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        let directory = tempfile::tempdir()?;
        let source = directory.path().join("generated.flac");
        let runner = Arc::new(ProcessRunner::new());
        runner
            .run(
                "ffmpeg",
                &[
                    "-v".into(),
                    "error".into(),
                    "-nostdin".into(),
                    "-f".into(),
                    "lavfi".into(),
                    "-i".into(),
                    "sine=frequency=440:duration=0.3".into(),
                    "-metadata".into(),
                    "album=Upstream album".into(),
                    source.to_string_lossy().into_owned(),
                ],
                RunOptions::default(),
            )
            .await?;
        let processor = AudioProcessor::new(runner, Tools::default(), false);
        let original = processor.probe(&source, CancellationToken::new()).await?;
        assert_eq!(
            original.tags.get("album").map(String::as_str),
            Some("Upstream album")
        );
        let options = TuneOptions::from_tuning("mp3", &AudioTuning::defaults("mp3"));
        let selection = text_selection(
            PLAYLIST,
            Path::new("tracks.txt"),
            "Artist - Track with album |  | Record | Disc 2\nArtist - Track without album",
        )?;
        for (track, expected_album) in selection.tracks.iter().zip([Some("Record | Disc 2"), None])
        {
            let output = processor
                .process_download(
                    &source,
                    directory.path(),
                    &options,
                    track,
                    CancellationToken::new(),
                    None,
                )
                .await?;
            assert_eq!(
                output.info.tags.get("album").map(String::as_str),
                expected_album
            );
            assert_eq!(output.info.tags.get("title"), Some(&track.title));
            assert_eq!(output.info.tags.get("artist"), track.artist.as_ref());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_durations_and_incomplete_rows() {
        for input in [
            "Artist - Title | 1:60",
            "Artist - Title | 1:5",
            "Artist - Title | 0:00",
            "Artist - Title | 4294967295:00",
            "Artist - | 1:02",
            "- Song",
            "Artist - Title | 1:60 | Album",
            "Artist - Title | 1:20|Album",
        ] {
            assert!(text_fields(input).is_none(), "{input}");
        }
    }

    #[tokio::test]
    async fn resolves_all_156_positions_and_rejects_missing_metadata_at_the_end() {
        let ids: Vec<_> = (1..=156).map(track).collect();
        for missing in [false, true] {
            let result = resolve(
                PLAYLIST,
                ids.clone(),
                |kind, id| async move {
                    if kind == "playlist" {
                        return Ok(playlist(156));
                    }
                    if missing && id == track(156) {
                        return Err(Error::new("UNAVAILABLE", "Track metadata is unavailable."));
                    }
                    Ok(json!({
                        "uri":format!("spotify:track:{id}"),
                        "name":id,
                        "artists":{"items":[{"name":"Artist"}]},
                        "duration":{"totalMilliseconds":120000},
                        "albumOfTrack":{"name":"Album"},
                        "playability":{"playable":id != track(61)}
                    }))
                },
                |_, _| Ok(()),
            )
            .await;
            if missing {
                let error = result.unwrap_err();
                assert_eq!(error.code, "INCOMPLETE_METADATA");
                assert!(error.message.contains("position 156 of 156"));
                continue;
            }
            let collection = result.unwrap();
            assert_eq!(collection.total_count, 156);
            assert_eq!(collection.unavailable_count, 1);
            assert_eq!(collection.tracks.len(), 155);
            for (position, expected) in ids.iter().enumerate().filter(|(index, _)| *index != 60) {
                let track = &collection.tracks[position - usize::from(position > 60)];
                assert_eq!(&track.id, expected);
                assert_eq!(track.collection_position, Some((position + 1) as f64));
            }
        }
    }
}
