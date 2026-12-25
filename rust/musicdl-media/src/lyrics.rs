use musicdl_core::{
    http::client_builder,
    safety::clean_text,
    types::{LibraryTrack, Track},
};
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

const MAX_LYRICS: usize = 64 * 1024;
const MAX_RESPONSE: usize = 512 * 1024;
static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .user_agent(concat!(
            "MusicDL/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/yklucz/MusicDL)"
        ))
        .build()
        .ok()
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimedLine {
    pub millis: u64,
    pub text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlaybackLyrics {
    Synced(Vec<TimedLine>),
    Plain(String),
}

fn timestamp(tag: &str) -> Option<u64> {
    let (minutes, remaining) = tag.split_once(':')?;
    let (seconds, fraction) = remaining.split_once('.').unwrap_or((remaining, ""));
    if minutes.is_empty()
        || seconds.is_empty()
        || ![minutes, seconds, fraction]
            .iter()
            .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
        || fraction.len() > 3
    {
        return None;
    }
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.parse::<u64>().ok().filter(|s| *s < 60)?;
    let millis = fraction.parse::<u64>().unwrap_or(0) * 10_u64.pow(3 - fraction.len() as u32);
    minutes
        .checked_mul(60_000)?
        .checked_add(seconds * 1000 + millis)
}

pub fn parse_lrc(lrc: &str) -> Vec<TimedLine> {
    if lrc.len() > MAX_LYRICS {
        return Vec::new();
    }
    let lrc = lrc.trim_start_matches('\u{feff}');
    let offset: i64 = lrc
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("[offset:")?
                .strip_suffix(']')?
                .trim()
                .parse()
                .ok()
        })
        .next_back()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for line in lrc.lines() {
        let mut text = line.trim_start();
        let mut times = Vec::new();
        while let Some((tag, rest)) = text.strip_prefix('[').and_then(|text| text.split_once(']')) {
            let Some(millis) = timestamp(tag) else { break };
            times.push(millis.saturating_add_signed(offset));
            text = rest;
        }
        let text = clean_text(text.trim());
        lines.extend(times.into_iter().map(|millis| TimedLine {
            millis,
            text: text.clone(),
        }));
    }
    lines.sort_by_key(|line| line.millis);
    lines
}

pub fn current_line(lines: &[TimedLine], position_seconds: f64) -> Option<usize> {
    if !position_seconds.is_finite() || position_seconds < 0.0 {
        return None;
    }
    let millis = (position_seconds * 1000.0 + 1e-6).floor() as u64;
    lines
        .partition_point(|line| line.millis <= millis)
        .checked_sub(1)
}

struct Signature<'a> {
    title: &'a str,
    artist: &'a str,
    album: &'a str,
    duration: f64,
}

impl Signature<'_> {
    fn usable(&self) -> bool {
        !self.title.is_empty()
            && !self.artist.is_empty()
            && self.duration.is_finite()
            && self.duration > 0.0
    }

    fn matches(&self, response: &Value, require_album: bool) -> bool {
        if response["instrumental"] == true
            || !response["duration"]
                .as_f64()
                .is_some_and(|d| (d - self.duration).abs() <= 3.0)
        {
            return false;
        }
        matches_text(&response["trackName"], self.title)
            && matches_text(&response["artistName"], self.artist)
            && (!require_album || matches_text(&response["albumName"], self.album))
    }
}

fn matches_text(value: &Value, expected: &str) -> bool {
    value.as_str().is_some_and(|s| {
        clean_text(s.trim()).to_lowercase() == clean_text(expected.trim()).to_lowercase()
    })
}

async fn request(path: &str, params: &[(&str, &str)]) -> Option<Value> {
    let mut response = CLIENT
        .as_ref()?
        .get(format!("https://lrclib.net/api/{path}"))
        .query(params)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_RESPONSE {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

fn signature_query<'a>(signature: &'a Signature<'a>, seconds: &'a str) -> [(&'a str, &'a str); 4] {
    [
        ("track_name", signature.title),
        ("artist_name", signature.artist),
        ("album_name", signature.album),
        ("duration", seconds),
    ]
}

fn plain(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.len() <= MAX_LYRICS)
        .then(|| text.lines().map(clean_text).collect::<Vec<_>>().join("\n"))
}

fn verified_lyrics(track: &Track, duration: f64, response: &Value) -> Option<String> {
    let signature = Signature {
        title: &track.title,
        artist: track.artist.as_deref()?,
        album: track.album.as_deref()?,
        duration,
    };
    signature
        .matches(response, true)
        .then(|| {
            let text = response["plainLyrics"].as_str()?;
            (text.len() <= 8192).then(|| plain(text)).flatten()
        })
        .flatten()
}

/// Optional plain lyrics tags for an already approved download.
pub async fn lookup(track: &Track, cancel: CancellationToken) -> Option<String> {
    let signature = Signature {
        title: &track.title,
        artist: track.artist.as_deref()?,
        album: track.album.as_deref()?,
        duration: track.duration?,
    };
    if !signature.usable() || signature.album.is_empty() {
        return None;
    }
    let seconds = signature.duration.round().to_string();
    let params = signature_query(&signature, &seconds);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = request("get", &params) => verified_lyrics(track, signature.duration, &result?),
    }
}

struct DownloadedLyrics {
    lyrics: PlaybackLyrics,
    raw: String,
}

fn response_lyrics(response: &Value) -> Option<DownloadedLyrics> {
    if let Some(raw) = response["syncedLyrics"].as_str() {
        let lines = parse_lrc(raw);
        if lines.iter().any(|line| !line.text.is_empty()) {
            return Some(DownloadedLyrics {
                lyrics: PlaybackLyrics::Synced(lines),
                raw: raw.into(),
            });
        }
    }
    let text = plain(response["plainLyrics"].as_str()?)?;
    Some(DownloadedLyrics {
        lyrics: PlaybackLyrics::Plain(text.clone()),
        raw: text,
    })
}

async fn fetch_playback(signature: &Signature<'_>) -> Option<DownloadedLyrics> {
    if !signature.usable() {
        return None;
    }
    let seconds = signature.duration.round().to_string();
    let params = signature_query(signature, &seconds);
    let exact = request("get", &params)
        .await
        .filter(|value| signature.matches(value, !signature.album.is_empty()))
        .and_then(|value| response_lyrics(&value));
    if exact
        .as_ref()
        .is_some_and(|value| matches!(value.lyrics, PlaybackLyrics::Synced(_)))
    {
        return exact;
    }
    let search = request("search", &params[..2]).await;
    let rows = search.as_ref().and_then(Value::as_array);
    let alternate = rows
        .into_iter()
        .flatten()
        .filter(|row| signature.matches(row, false))
        .filter_map(|row| {
            let item = response_lyrics(row)?;
            let rank = i32::from(matches!(item.lyrics, PlaybackLyrics::Synced(_))) * 4
                + i32::from(matches_text(&row["albumName"], signature.album)) * 2
                + i32::from(
                    row["duration"]
                        .as_f64()
                        .is_some_and(|d| (d - signature.duration).abs() <= 1.0),
                );
            Some((rank, item))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, item)| item);
    if alternate
        .as_ref()
        .is_some_and(|item| matches!(item.lyrics, PlaybackLyrics::Synced(_)))
    {
        alternate
    } else {
        exact.or(alternate)
    }
}

fn sidecar(audio: &Path, suffix: &str) -> PathBuf {
    let mut path = audio.as_os_str().to_os_string();
    path.push(suffix);
    path.into()
}

async fn read_cache(path: &Path) -> Option<String> {
    let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LYRICS as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await
        .ok()?
        .take((MAX_LYRICS + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > MAX_LYRICS {
        return None;
    }
    String::from_utf8(bytes).ok()
}

async fn playback_lyrics(track: &LibraryTrack) -> Option<PlaybackLyrics> {
    let audio = Path::new(&track.path);
    let lyric_file = sidecar(audio, ".lrc");
    for path in [&lyric_file, &audio.with_extension("lrc")] {
        if let Some(text) = read_cache(path).await {
            let lines = parse_lrc(&text);
            if lines.iter().any(|line| !line.text.is_empty()) {
                return Some(PlaybackLyrics::Synced(lines));
            }
        }
    }
    let plain_file = sidecar(audio, ".lyrics.txt");
    if let Some(text) = read_cache(&plain_file).await.and_then(|text| plain(&text)) {
        return Some(PlaybackLyrics::Plain(text));
    }
    if !tokio::fs::metadata(audio).await.ok()?.is_file() {
        return None;
    }
    let found = fetch_playback(&Signature {
        title: &track.title,
        artist: &track.artist,
        album: &track.album,
        duration: track.duration,
    })
    .await?;
    let path = match &found.lyrics {
        PlaybackLyrics::Synced(_) => lyric_file,
        PlaybackLyrics::Plain(_) => plain_file,
    };
    let _ = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut cache = tempfile::NamedTempFile::new_in(parent)?;
        cache.write_all(found.raw.as_bytes())?;
        cache.persist_noclobber(path)?;
        Ok(())
    })
    .await;
    Some(found.lyrics)
}

pub async fn for_playback(
    track: &LibraryTrack,
    cancel: CancellationToken,
) -> Option<PlaybackLyrics> {
    tokio::select! { biased; _ = cancel.cancelled() => None, result = playback_lyrics(track) => result }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_plain_lyrics_that_match_the_release() {
        let track = Track {
            title: "Test song".into(),
            artist: Some("Test Artist".into()),
            album: Some("Album".into()),
            ..Track::default()
        };
        let mut response = serde_json::json!({"trackName":"Test Song","artistName":"Test Artist","albumName":"Album","duration":123,"plainLyrics":"Synthetic line one\nSynthetic line two"});
        assert!(
            verified_lyrics(&track, 123.0, &response)
                .unwrap()
                .contains('\n')
        );
        response["duration"] = 155.into();
        assert!(verified_lyrics(&track, 123.0, &response).is_none());
    }

    #[test]
    fn lrc_timestamps_follow_position_forward_and_backward() {
        let lines = parse_lrc(
            "\u{feff}[ar:Artist]\r\n[offset:25]\r\n[00:01.2][00:05.123] Repeat\r\n[00:03] Next\r\n[00:60.00] Invalid\r\n",
        );
        assert_eq!(
            lines.iter().map(|line| line.millis).collect::<Vec<_>>(),
            [1225, 3025, 5148]
        );
        assert_eq!(lines[2].text, "Repeat");
        assert_eq!(current_line(&lines, 1.224), None);
        assert_eq!(current_line(&lines, 1.225), Some(0));
        assert_eq!(current_line(&lines, 5.148), Some(2));
        assert_eq!(current_line(&lines, 3.1), Some(1));
    }
}
