use musicdl_core::types::Track;
use regex::Regex;
use std::{path::Path, sync::LazyLock};

pub fn yt_base_args() -> Vec<String> {
    [
        "--ignore-config",
        "--no-exec",
        "--no-warnings",
        "--no-js-runtimes",
        "--js-runtimes",
        "deno",
        "--socket-timeout",
        "30",
        "--retries",
        "2",
    ]
    .map(String::from)
    .to_vec()
}

/// Use the same exact Deno command that doctor checks. Paths remain literal args.
pub fn with_deno(mut args: Vec<String>, deno: &str) -> Vec<String> {
    if let Some(index) = args.iter().position(|arg| arg == "--js-runtimes")
        && let Some(value) = args.get_mut(index + 1)
    {
        *value = format!("deno:{deno}");
    }
    args
}
pub fn yt_metadata_args(url: &str, collection: bool) -> Vec<String> {
    let mut args = yt_base_args();
    args.extend(["--skip-download", "--dump-single-json"].map(String::from));
    args.extend(
        if collection {
            vec!["--yes-playlist", "--flat-playlist"]
        } else {
            vec!["--no-playlist"]
        }
        .into_iter()
        .map(String::from),
    );
    args.extend(["--".into(), url.into()]);
    args
}
pub fn yt_download_args(
    track: &Track,
    output: &Path,
    lossless: bool,
    public_only: bool,
) -> Vec<String> {
    let mut args = yt_base_args();
    // Keep yt-dlp's stderr available for download failures, including missing formats.
    args.retain(|arg| arg != "--no-warnings");
    args.extend(
        [
            "--no-playlist",
            "--no-overwrites",
            "--newline",
            "--progress",
            "--no-simulate",
            "--progress-template",
            "download:MUSICDL_PROGRESS %(progress)j",
            "--print",
            "after_move:MUSICDL_FILE %(filepath)j",
            "-f",
        ]
        .map(String::from),
    );
    let format = if lossless {
        "bestaudio[acodec~=\"^(flac|alac|pcm_|wavpack|ape)\"]/best[acodec~=\"^(flac|alac|pcm_|wavpack|ape)\"]/bestaudio[ext=flac]/best[ext=flac]/bestaudio[ext=wav]/best[ext=wav]/bestaudio/best"
    } else {
        "bestaudio/best"
    };
    args.push(if public_only {
        // Other transport types can invoke programs that do not honor HTTP proxy settings.
        format.split('/').map(|choice| {
            format!("{choice}[protocol~=\"^(https?|m3u8(_native)?|http_dash_segments(_generator)?)$\"]")
        }).collect::<Vec<_>>().join("/")
    } else {
        format.into()
    });
    args.extend([
        "-o".into(),
        output.to_string_lossy().into_owned(),
        "--".into(),
        track.url.clone(),
    ]);
    args
}

fn normalized(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let words: String = text
        .nfkd()
        .filter(|ch| {
            !matches!(ch, '\'' | '’') && !unicode_normalization::char::is_combining_mark(*ch)
        })
        .flat_map(char::to_lowercase)
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect();
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn remove_video_suffix(mut title: &str) -> &str {
    const LABELS: &[&str] = &[
        " official music video",
        " official video",
        " official audio",
        " official lyric video",
        " lyric video",
        " lyrics",
        " audio",
        " music video",
    ];
    while let Some(prefix) = LABELS.iter().find_map(|label| title.strip_suffix(label)) {
        title = prefix;
    }
    title
}

fn normalized_title(text: &str) -> String {
    static TAGS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\[[^\]]*\]|\(\s*(?:feat|ft)\.?\s+[^)]*\)|",
            r"\(\s*(?:official\s+(?:music\s+video|video|audio|lyric\s+video)|",
            r"lyric\s+video|lyrics|audio|music\s+video)\s*\)"
        ))
        .expect("title tag pattern")
    });
    let text = normalized(&TAGS.replace_all(text, " "));
    let end = [" feat ", " ft "]
        .iter()
        .filter_map(|marker| text.find(marker))
        .min()
        .unwrap_or(text.len());
    remove_video_suffix(&text[..end]).to_owned()
}

fn contains_phrase(title: &str, phrase: &str) -> bool {
    title.match_indices(phrase).any(|(start, _)| {
        let end = start + phrase.len();
        (start == 0 || title.as_bytes()[start - 1] == b' ')
            && (end == title.len() || title.as_bytes()[end] == b' ')
    })
}

fn unrequested_version(requested: &str, candidate: &str, artists: &[String]) -> bool {
    const VERSIONS: &[&[&str]] = &[
        &["live"],
        &["karaoke"],
        &["cover"],
        &["sped up", "speed up", "spedup", "speedup"],
        &["nightcore"],
        &["slowed"],
    ];
    let candidate = [" - ", " – ", " — "]
        .iter()
        .find_map(|separator| {
            let (credit, title) = candidate.split_once(separator)?;
            artists.contains(&normalized(credit)).then_some(title)
        })
        .unwrap_or(candidate);
    let candidate = normalized(candidate);
    VERSIONS.iter().any(|labels| {
        labels
            .iter()
            .any(|label| contains_phrase(&candidate, label))
            && !labels.iter().any(|label| contains_phrase(requested, label))
    })
}

pub const SPOTIFY_MATCH_THRESHOLD: u8 = 80;

pub struct SpotifyMatch {
    pub track: Option<Track>,
    pub best_rejected: Option<Track>,
    pub confidence: u8,
}

pub(crate) fn select_spotify_match(track: &Track, candidates: Vec<Track>) -> SpotifyMatch {
    let requested = normalized(&track.title);
    let title = normalized_title(&track.title);
    let artists: Vec<_> = track
        .artist
        .as_deref()
        .unwrap_or_default()
        .split(", ")
        .map(normalized)
        .filter(|name| !name.is_empty())
        .collect();
    if title.is_empty() || artists.is_empty() {
        return SpotifyMatch {
            track: None,
            best_rejected: None,
            confidence: 0,
        };
    }
    let mut best = None;
    for candidate in candidates {
        let name = normalized(&candidate.title);
        if unrequested_version(&requested, &candidate.title, &artists) {
            continue;
        }
        let channel = normalized(candidate.artist.as_deref().unwrap_or_default());
        let title_only = normalized_title(&candidate.title);
        let channel_matches = artists.iter().any(|artist| {
            channel == *artist
                || channel.strip_suffix(" topic") == Some(artist.as_str())
                || channel.strip_suffix(" vevo") == Some(artist.as_str())
                || channel == format!("{}vevo", artist.replace(' ', ""))
        });
        let title_has_artist = artists.iter().any(|artist| {
            title_only == format!("{artist} {title}") || title_only == format!("{title} {artist}")
        });
        if title_only != title && !title_has_artist {
            continue;
        }
        let distance = track
            .duration
            .zip(candidate.duration)
            .filter(|(expected, actual)| {
                expected.is_finite() && *expected > 0.0 && actual.is_finite() && *actual > 0.0
            })
            .map(|(expected, actual)| (expected - actual).abs());
        let official =
            name.ends_with(" official audio") || channel_matches && channel.ends_with(" topic");
        let mut score: u8 = 62
            + match (channel_matches, title_has_artist) {
                (true, true) => 30,
                (true, false) => 26,
                (false, true) => 22,
                (false, false) => 0,
            };
        match distance {
            Some(delta) if delta > 30.0 => continue,
            Some(delta) if delta > 10.0 => score = score.saturating_sub(15),
            Some(delta) if delta <= 3.0 => {
                score = score.saturating_add(12 - (delta * 2.0).round() as u8)
            }
            None if !(track.is_spotify_text_entry() && track.duration.is_none()) => {
                score = score.min(SPOTIFY_MATCH_THRESHOLD - 1);
            }
            _ => {}
        }
        if name.ends_with(" lyrics") || name.ends_with(" lyric video") {
            score = score.saturating_sub(7);
        }
        let score = score.min(100);
        let rank = (score, official);
        if best.as_ref().is_none_or(|(previous, _)| rank > *previous) {
            best = Some((rank, candidate));
        }
    }
    match best {
        Some(((confidence, _), track)) if confidence >= SPOTIFY_MATCH_THRESHOLD => SpotifyMatch {
            track: Some(track),
            best_rejected: None,
            confidence,
        },
        Some(((confidence, _), track)) => SpotifyMatch {
            track: None,
            best_rejected: Some(track),
            confidence,
        },
        None => SpotifyMatch {
            track: None,
            best_rejected: None,
            confidence: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_the_artist_release_and_rejects_alternate_versions() {
        let candidate = |id: &str, title: &str, artist: &str, duration| Track {
            id: id.into(),
            title: title.into(),
            artist: Some(artist.into()),
            duration: Some(duration),
            ..Track::default()
        };
        let track = candidate("spotify", "Bài hát", "Nghệ sĩ", 200.0);
        let alternatives = vec![
            candidate(
                "lyrics",
                "Nghệ sĩ - Bài hát (Lyrics)",
                "Lyrics channel",
                200.0,
            ),
            candidate("cover", "Nghệ sĩ - Bài hát (Cover)", "Cover artist", 200.0),
            candidate(
                "long",
                "Nghệ sĩ - Bài hát (Official Video)",
                "Nghệ sĩ",
                265.0,
            ),
        ];
        let mut with_audio = alternatives.clone();
        with_audio.push(candidate(
            "studio",
            "Bai hat (Official Audio)",
            "Nghệ sĩ - Topic",
            203.0,
        ));
        assert_eq!(
            select_spotify_match(&track, with_audio).track.unwrap().id,
            "studio"
        );
        assert!(
            select_spotify_match(&track, alternatives.into_iter().skip(1).collect())
                .track
                .is_none()
        );
    }

    #[test]
    fn normalizes_video_labels_and_feature_credits_but_keeps_title_words() {
        for (raw, expected) in [
            (
                "Be Quiet and Drive (Far Away)",
                "be quiet and drive far away",
            ),
            ("Alison (Official Video)", "alison"),
            ("Sapphire (feat. X)", "sapphire"),
            ("Alison [Remastered] (Official Audio)", "alison"),
            ("  Sapphire   ft. X  ", "sapphire"),
            ("Alison (Lyrics)", "alison"),
            ("Alison’s Halo — Dozen", "alisons halo dozen"),
        ] {
            assert_eq!(normalized_title(raw), expected, "{raw}");
        }
    }

    #[test]
    fn duration_bands_reward_close_matches_and_reject_distant_versions() {
        let track = Track {
            title: "Song".into(),
            artist: Some("Artist".into()),
            duration: Some(100.0),
            ..Track::default()
        };
        for (duration, score, matched) in [
            (97.0, 94, true),
            (103.0, 94, true),
            (103.01, 88, true),
            (110.0, 88, true),
            (110.01, 73, false),
            (130.0, 73, false),
            (130.01, 0, false),
            (145.0, 0, false),
        ] {
            let result = select_spotify_match(
                &track,
                vec![Track {
                    duration: Some(duration),
                    ..track.clone()
                }],
            );
            assert_eq!(result.track.is_some(), matched, "duration {duration}");
            assert_eq!(result.confidence, score, "duration {duration}");
        }
    }

    #[test]
    fn rejects_unrequested_versions_even_in_bracketed_tags() {
        let track = Track {
            title: "Song".into(),
            artist: Some("Artist".into()),
            duration: Some(100.0),
            ..Track::default()
        };
        for label in [
            "Live at the arena",
            "Sped-Up",
            "Karaoke",
            "Cover",
            "Nightcore",
        ] {
            let candidate = Track {
                title: format!("[{label}] Artist - Song (Official Audio)"),
                ..track.clone()
            };
            assert!(
                select_spotify_match(&track, vec![candidate])
                    .track
                    .is_none(),
                "{label}"
            );
        }

        let requested = Track {
            title: "Song (Live)".into(),
            ..track
        };
        assert!(
            select_spotify_match(&requested, vec![requested.clone()])
                .track
                .is_some()
        );
    }

    #[test]
    fn matching_artist_credit_and_channel_raise_the_score() {
        let requested = Track {
            title: "Alison".into(),
            artist: Some("Slowdive".into()),
            duration: Some(100.0),
            ..Track::default()
        };
        for (title, artist, expected) in [
            ("Slowdive - Alison", "Label", 90),
            ("Alison", "Slowdive - Topic", 94),
            ("Slowdive - Alison", "Slowdive - Topic", 98),
        ] {
            let candidate = Track {
                title: title.into(),
                artist: Some(artist.into()),
                duration: Some(103.0),
                ..requested.clone()
            };
            let result = select_spotify_match(&requested, vec![candidate]);
            assert!(result.track.is_some());
            assert_eq!(result.confidence, expected);
        }
    }

    #[test]
    fn missing_duration_is_optional_only_for_text_list_entries() {
        let mut track = Track {
            key: "spotify:fixture".into(),
            provider: "spotify".into(),
            title: "Song".into(),
            artist: Some("Artist".into()),
            ..Track::default()
        };
        let candidate = Track {
            artist: Some("Artist - Topic".into()),
            duration: Some(100.0),
            ..track.clone()
        };
        assert!(
            select_spotify_match(&track, vec![candidate.clone()])
                .track
                .is_none()
        );
        track.key = format!("{}fixture", Track::SPOTIFY_TEXT_KEY_PREFIX);
        let wrong_artist = Track {
            artist: Some("Another artist".into()),
            ..candidate.clone()
        };
        assert!(
            select_spotify_match(&track, vec![wrong_artist])
                .track
                .is_none()
        );
        assert_eq!(
            select_spotify_match(&track, vec![candidate.clone()]).confidence,
            88
        );
        track.duration = Some(111.0);
        assert!(
            select_spotify_match(&track, vec![candidate])
                .track
                .is_none()
        );
    }
}
