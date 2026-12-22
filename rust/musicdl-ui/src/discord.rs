mod ipc;

use crate::player::Player;
use ipc::Connection;
use musicdl_core::{
    safety::{clean_text, validate_url},
    settings::{Settings, discord_application_id},
    store::{Store, now_ms},
    types::LibraryTrack,
};
use musicdl_library::mtime_ms;
use musicdl_playback::PlaybackStatus;
use serde_json::{Value, json};
use std::{fs, time::Duration};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

const UPDATE_INTERVAL: Duration = Duration::from_secs(4);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(5);
const REFRESH_INTERVAL: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Activity {
    app_id: String,
    track_id: String,
    cover: Option<CoverSource>,
    title: String,
    artist: String,
    album: String,
    start_ms: i64,
    end_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CoverSource {
    path: String,
    hash: String,
    size: u64,
    mtime: u64,
}

impl CoverSource {
    fn artwork(&self, store: &Store) -> Option<String> {
        let metadata = fs::symlink_metadata(&self.path).ok()?;
        if !metadata.is_file()
            || metadata.len() != self.size
            || mtime_ms(&metadata).ok()?.to_bits() != self.mtime
        {
            return None;
        }
        let artwork = store.completed_artwork_at(&self.path, &self.hash).ok()??;
        public_cover(&artwork)
    }
}

impl Activity {
    fn playing(app_id: &str, track: &LibraryTrack, position: f64, wall_time: i64) -> Self {
        let duration = track
            .duration
            .is_finite()
            .then_some(track.duration)
            .filter(|&value| value > 0.0);
        let position = if position.is_finite() {
            position.clamp(0.0, duration.unwrap_or(f64::MAX))
        } else {
            0.0
        };
        let start_ms = wall_time.saturating_sub((position * 1_000.0) as i64).max(0);
        Self {
            app_id: app_id.into(),
            track_id: track.id.clone(),
            cover: track.hash.as_ref().map(|hash| CoverSource {
                path: track.path.clone(),
                hash: hash.clone(),
                size: track.size,
                mtime: track.mtime.to_bits(),
            }),
            title: display_text(&track.title),
            artist: display_text(&track.artist),
            album: display_text(&track.album),
            start_ms,
            end_ms: duration.map(|duration| start_ms.saturating_add((duration * 1_000.0) as i64)),
        }
    }

    fn same_playback(&self, other: &Self) -> bool {
        self.app_id == other.app_id
            && self.track_id == other.track_id
            && self.cover == other.cover
            && self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.start_ms.abs_diff(other.start_ms) < 1_500
            && match (self.end_ms, other.end_ms) {
                (Some(left), Some(right)) => left.abs_diff(right) < 1_500,
                (None, None) => true,
                _ => false,
            }
    }

    fn payload(&self, cover: Option<&str>) -> Value {
        let mut timestamps = json!({ "start": self.start_ms / 1_000 });
        if let Some(end) = self.end_ms {
            timestamps["end"] = json!(end / 1_000);
        }
        let byline = match (self.artist.as_str(), self.album.as_str()) {
            ("", "") => "MusicDL".into(),
            ("", album) => album.into(),
            (artist, "") => artist.into(),
            (artist, album) => display_text(&format!("{artist} · {album}")),
        };
        let mut payload = json!({
            "name": "MusicDL",
            "type": 2,
            "status_display_type": 0,
            "details": if self.title.is_empty() { "Untitled track" } else { &self.title },
            "state": byline,
            "timestamps": timestamps,
        });
        if let Some(cover) = cover {
            payload["assets"] = json!({
                "large_image": cover,
                "large_text": if self.album.is_empty() { "MusicDL" } else { &self.album },
            });
        }
        payload
    }
}

fn display_text(value: &str) -> String {
    let text = clean_text(value);
    let text = text.trim();
    text[..text.floor_char_boundary(128)].trim_end().to_owned()
}

fn public_cover(value: &str) -> Option<String> {
    let mut url = validate_url(value, false).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !matches!(url.host_str(), Some("i.scdn.co" | "i.ytimg.com"))
    {
        return None;
    }
    url.set_query(None);
    Some(url.into())
}

pub(crate) struct Presence {
    requests: watch::Sender<Option<Activity>>,
    task: JoinHandle<()>,
    development_id: Option<String>,
}

impl Presence {
    pub fn start(store: Store) -> Self {
        let (requests, desired) = watch::channel(None);
        let development_id = std::env::var("MUSICDL_DISCORD_APP_ID")
            .ok()
            .as_deref()
            .and_then(discord_application_id)
            .map(str::to_owned);
        Self {
            requests,
            task: tokio::spawn(publish(store, desired)),
            development_id,
        }
    }

    pub fn sync(&self, settings: &Settings, player: &Player) {
        let id = settings
            .discord_application_id
            .as_deref()
            .or(self.development_id.as_deref());
        let track = id.zip(player.track()).filter(|_| settings.discord_presence);
        let next = match (track, player.status()) {
            (Some((id, track)), PlaybackStatus::Playing) => {
                Some(Activity::playing(id, track, player.position(), now_ms()))
            }
            (Some((id, track)), PlaybackStatus::Loading)
                if self.requests.borrow().as_ref().is_some_and(|activity| {
                    activity.app_id == id && activity.track_id == track.id
                }) =>
            {
                // Seeking restarts the decoder. Keep this track visible until
                // the first new playback position is available.
                return;
            }
            _ => None,
        };
        self.requests.send_if_modified(move |current| {
            if match (&*current, &next) {
                (Some(current), Some(next)) => current.same_playback(next),
                (None, None) => true,
                _ => false,
            } {
                return false;
            }
            *current = next;
            true
        });
    }

    pub async fn shutdown(self) {
        drop(self.requests);
        let _ = self.task.await;
    }
}

async fn publish(store: Store, mut desired: watch::Receiver<Option<Activity>>) {
    let mut connection: Option<(String, Connection)> = None;
    let mut last_sent: Option<Activity> = None;
    let mut cover: Option<(CoverSource, Option<String>)> = None;
    let mut next_attempt = Instant::now();
    let mut refresh = Instant::now();
    loop {
        if desired.has_changed().is_err() {
            break;
        }
        let request = desired.borrow_and_update().clone();
        let wanted_id = request.as_ref().map(|request| request.app_id.as_str());
        if connection.as_ref().map(|(id, _)| id.as_str()) != wanted_id
            && let Some((_, mut old)) = connection.take()
        {
            let _ = old.set_activity(None).await;
            last_sent = None;
            next_attempt = Instant::now();
        }
        let Some(request) = request else {
            next_attempt = Instant::now();
            if desired.changed().await.is_err() {
                break;
            }
            continue;
        };
        let now = Instant::now();
        if now >= next_attempt && (last_sent.as_ref() != Some(&request) || now >= refresh) {
            if connection.is_none() {
                let connected = tokio::select! {
                    result = Connection::connect(&request.app_id) => result,
                    _ = desired.changed() => continue,
                };
                if let Ok(client) = connected {
                    connection = Some((request.app_id.clone(), client));
                } else {
                    next_attempt = Instant::now() + RECONNECT_INTERVAL;
                }
            }
            if let Some((_, client)) = &mut connection {
                if let Some(source) = request.cover.as_ref()
                    && cover.as_ref().is_none_or(|(cached, _)| cached != source)
                {
                    let store = store.clone();
                    let source = source.clone();
                    let task_source = source.clone();
                    let artwork = tokio::task::spawn_blocking(move || task_source.artwork(&store))
                        .await
                        .ok()
                        .flatten();
                    cover = Some((source, artwork));
                }
                if desired.has_changed().unwrap_or(true) {
                    continue;
                }
                let artwork = cover
                    .as_ref()
                    .filter(|(source, _)| request.cover.as_ref() == Some(source))
                    .and_then(|(_, artwork)| artwork.as_deref());
                if client
                    .set_activity(Some(request.payload(artwork)))
                    .await
                    .is_ok()
                {
                    last_sent = Some(request.clone());
                    next_attempt = Instant::now() + UPDATE_INTERVAL;
                    refresh = Instant::now() + REFRESH_INTERVAL;
                } else {
                    connection = None;
                    last_sent = None;
                    next_attempt = Instant::now() + RECONNECT_INTERVAL;
                }
            }
        }
        let wake = if last_sent.as_ref() == Some(&request) {
            refresh
        } else {
            next_attempt
        };
        tokio::select! {
            changed = desired.changed() => if changed.is_err() { break; },
            _ = tokio::time::sleep_until(wake) => {}
        }
    }
    if let Some((_, mut client)) = connection {
        let _ = client.set_activity(None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announces_unicode_and_rebases_timestamps_after_seek() {
        let track = LibraryTrack {
            id: "fixture".into(),
            path: "/local/music.mp3".into(),
            title: "Thì Thầm".into(),
            artist: "EREN; Higo".into(),
            album: "MỘNG".into(),
            duration: 180.0,
            ..LibraryTrack::default()
        };
        let start = Activity::playing("fixture-app", &track, 30.0, 1_000_000);
        assert!(start.same_playback(&Activity::playing("fixture-app", &track, 30.5, 1_000_500)));
        let sought = Activity::playing("fixture-app", &track, 80.0, 1_000_500);
        assert!(!start.same_playback(&sought));
        let payload = start.payload(Some("https://i.scdn.co/image/fixture"));
        assert_eq!(payload["type"], 2);
        assert_eq!(payload["details"], "Thì Thầm");
        assert_eq!(payload["state"], "EREN; Higo · MỘNG");
        assert_eq!(payload["timestamps"], json!({"start": 970, "end": 1150}));
        assert_eq!(payload["assets"]["large_text"], "MỘNG");
        assert_eq!(sought.payload(None)["timestamps"]["start"], 920);
        assert!(!payload.to_string().contains("/local/"));
        assert!(start.payload(None).get("assets").is_none());
    }

    #[test]
    fn limits_artwork_to_known_public_https_hosts() {
        let public = "https://i.ytimg.com/vi/fixture/hqdefault.jpg";
        assert_eq!(
            public_cover(&format!("{public}?value=private")),
            Some(public.into())
        );
        assert!(public_cover("https://localhost/cover").is_none());
        assert!(public_cover("https://i.scdn.co.example/cover").is_none());
        assert!(public_cover("https://user@i.scdn.co/image/a").is_none());
        assert!(public_cover("http://i.scdn.co/image/a").is_none());
    }

    #[test]
    fn cover_must_match_the_indexed_output() -> musicdl_core::error::Result<()> {
        use musicdl_core::{
            store::JobPatch,
            types::{Job, Track},
        };
        let root = tempfile::tempdir()?;
        let file = root.path().join("song.mp3");
        fs::write(&file, b"song")?;
        let path = file.to_string_lossy().into_owned();
        let metadata = fs::metadata(&file)?;
        let cover = CoverSource {
            path: path.clone(),
            hash: "new-file".into(),
            size: metadata.len(),
            mtime: mtime_ms(&metadata)?.to_bits(),
        };
        let store = Store::open(root.path().join("library.sqlite"))?;
        let add_job = |hash: &str, url: &str| -> musicdl_core::error::Result<()> {
            store.add_job(&Job {
                id: hash.into(),
                format: "mp3".into(),
                status: "completed".into(),
                track: Track {
                    key: hash.into(),
                    artwork_url: Some(url.into()),
                    ..Track::default()
                },
                ..Job::default()
            })?;
            store.update_job(
                hash,
                &JobPatch {
                    output_path: path.clone().into(),
                    file_hash: hash.to_owned().into(),
                    ..JobPatch::default()
                },
            )?;
            Ok(())
        };
        let new_url = "https://i.scdn.co/image/current";
        add_job(&cover.hash, new_url)?;
        add_job("old-file", "https://i.scdn.co/image/old")?;
        assert_eq!(cover.artwork(&store).as_deref(), Some(new_url));
        fs::write(&file, b"different song")?;
        assert_eq!(cover.artwork(&store), None);
        Ok(())
    }
}
