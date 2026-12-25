mod ipc;

use crate::player::Player;
use ipc::Connection;
use musicdl_core::{
    safety::{clean_text, hash_file, validate_url},
    settings::{Settings, discord_application_id},
    store::{Store, now_ms},
    types::LibraryTrack,
};
use musicdl_playback::{PlaybackStatus, QueuePosition, TrackCursor, TrackHandoff};
use serde_json::{Value, json};
use std::{fs, future::pending, time::Duration};
use tokio::{sync::mpsc, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

const UPDATE_INTERVAL: Duration = Duration::from_secs(4);
const RECONNECT_INTERVAL: Duration = Duration::from_secs(5);
const REFRESH_INTERVAL: Duration = Duration::from_secs(20);
const ACTIVITY_TEXT_LIMIT: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Activity {
    app_id: String,
    track_id: String,
    queue_index: Option<usize>,
    cursor: Option<TrackCursor>,
    cover: Option<CoverSource>,
    title: String,
    artist: String,
    start_ms: i64,
    end_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CoverSource {
    path: String,
    hash: String,
    size: u64,
}

impl CoverSource {
    fn artwork(&self, store: &Store) -> Option<String> {
        let metadata = fs::symlink_metadata(&self.path).ok()?;
        if !metadata.is_file() || metadata.len() != self.size {
            return None;
        }
        let artwork = store
            .completed_artwork_at(&self.path, &self.hash)
            .ok()?
            .and_then(|url| public_cover(&url))
            .or_else(|| {
                let mut covers = store
                    .completed_artwork_for_hash(&self.hash)
                    .ok()?
                    .into_iter()
                    .filter_map(|url| public_cover(&url));
                let first = covers.next()?;
                covers.all(|url| url == first).then_some(first)
            })?;
        // A moved or copied file only retains its artwork when its bytes still match the receipt.
        (hash_file(&self.path).ok()? == self.hash).then_some(artwork)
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
            queue_index: None,
            cursor: None,
            cover: track.hash.as_ref().map(|hash| CoverSource {
                path: track.path.clone(),
                hash: hash.clone(),
                size: track.size,
            }),
            title: display_text(&track.title),
            artist: display_text(&track.artist),
            start_ms,
            end_ms: duration.map(|duration| start_ms.saturating_add((duration * 1_000.0) as i64)),
        }
    }

    fn same_track(&self, other: &Self) -> bool {
        self.app_id == other.app_id
            && self.track_id == other.track_id
            && self.queue_index == other.queue_index
    }

    fn same_playback(&self, other: &Self) -> bool {
        self.same_track(other)
            && self.cursor == other.cursor
            && self.cover == other.cover
            && self.title == other.title
            && self.artist == other.artist
            && self.start_ms.abs_diff(other.start_ms) < 1_500
            && match (self.end_ms, other.end_ms) {
                (Some(left), Some(right)) => left.abs_diff(right) < 1_500,
                (None, None) => true,
                _ => false,
            }
    }

    fn is_playing(&self) -> bool {
        self.cursor.as_ref().is_none_or(TrackCursor::is_playing)
    }

    fn payload(&self, cover: Option<&str>) -> Value {
        let mut timestamps = json!({ "start": self.start_ms / 1_000 });
        if let Some(end) = self.end_ms {
            timestamps["end"] = json!(end / 1_000);
        }
        let has_artist = !self.artist.is_empty();
        let title = if self.title.is_empty() {
            "Untitled track"
        } else {
            &self.title
        };
        let mut payload = json!({
            "name": "MusicDL",
            "type": 2,
            // Status type 1 uses the artist from the state field. Type 0 uses the app name.
            "status_display_type": u8::from(has_artist),
            "details": title,
            "timestamps": timestamps,
        });
        if has_artist {
            payload["state"] = json!(self.artist);
        }
        if let Some(cover) = cover {
            payload["assets"] = json!({ "large_image": cover });
        }
        payload
    }
}

fn display_text(value: &str) -> String {
    let text = clean_text(value);
    let text = text.trim();
    text[..text.floor_char_boundary(ACTIVITY_TEXT_LIMIT)]
        .trim_end()
        .to_owned()
}

fn public_cover(value: &str) -> Option<String> {
    let mut url = validate_url(value, false).ok()?;
    if url.scheme() != "https" || url.port().is_some() {
        return None;
    }
    match url.host_str() {
        Some("i.scdn.co" | "i.ytimg.com") => {}
        Some("image-cdn-ak.spotifycdn.com" | "image-cdn-fa.spotifycdn.com")
            if url.path().starts_with("/image/") => {}
        _ => return None,
    }
    url.set_query(None);
    Some(url.into())
}

pub(crate) struct Presence {
    requests: mpsc::UnboundedSender<Update>,
    task: JoinHandle<()>,
    development_id: Option<String>,
    current: Option<Activity>,
    observed: Option<TrackCursor>,
    permission: Option<PresencePermission>,
}

struct PresencePermission {
    app_id: String,
    private_through: Option<QueuePosition>,
    revoked: CancellationToken,
}

impl PresencePermission {
    fn allows(&self, cursor: &TrackCursor) -> bool {
        self.private_through.as_ref().is_none_or(|cutoff| {
            cursor
                .queue_position()
                .is_none_or(|entry| !entry.is_at_or_before(cutoff))
        })
    }
}

struct Update {
    activity: Option<Activity>,
    handoff: bool,
    revoked: CancellationToken,
}

impl Presence {
    pub fn start(store: Store) -> Self {
        let (requests, desired) = mpsc::unbounded_channel();
        let development_id = std::env::var("MUSICDL_DISCORD_APP_ID")
            .ok()
            .as_deref()
            .and_then(discord_application_id)
            .map(str::to_owned);
        Self {
            requests,
            task: tokio::spawn(publish(store, desired, None, Connection::connect)),
            development_id,
            current: None,
            observed: None,
            permission: None,
        }
    }

    fn update_permission(&mut self, settings: &Settings, player: &Player) {
        let app_id = if settings.discord_presence {
            settings
                .discord_application_id
                .as_deref()
                .or(self.development_id.as_deref())
        } else {
            None
        };
        if self
            .permission
            .as_ref()
            .map(|permission| permission.app_id.as_str())
            == app_id
        {
            return;
        }
        let next = app_id.map(|app_id| PresencePermission {
            app_id: app_id.into(),
            // The output callback advances before the worker sends handoffs.
            // Keep entries already reached under the prior setting private.
            private_through: player.rendered_through(),
            revoked: CancellationToken::new(),
        });
        if let Some(old) = std::mem::replace(&mut self.permission, next) {
            // Revocation must outrun the FIFO, including a handshake in flight.
            old.revoked.cancel();
        }
        self.current = None;
    }

    pub fn handoff(&mut self, settings: &Settings, player: &Player, handoff: TrackHandoff) {
        self.update_permission(settings, player);
        let Some(track) = player.handoff_track(&handoff) else {
            return;
        };
        self.observed = Some(handoff.cursor.clone());
        if let Some(permission) = &self.permission
            && permission.allows(&handoff.cursor)
        {
            let mut activity = Activity::playing(
                &permission.app_id,
                track,
                handoff.position,
                now_ms().saturating_sub(handoff.played_at.elapsed().as_millis() as i64),
            );
            activity.queue_index = Some(handoff.index);
            activity.cursor = Some(handoff.cursor);
            self.submit(Some(activity), true);
        }
    }

    pub fn sync(&mut self, settings: &Settings, player: &Player) {
        self.update_permission(settings, player);
        let snapshot = player.snapshot();
        let cursor = player.cursor(&snapshot);
        let track = self
            .permission
            .as_ref()
            .filter(|permission| {
                cursor
                    .as_ref()
                    .is_none_or(|cursor| permission.allows(cursor))
            })
            .map(|permission| permission.app_id.as_str())
            .zip(player.track_at(&snapshot));
        let queue_index = player.index_at(&snapshot);
        let next = match (track, player.status_at(&snapshot)) {
            (Some((id, track)), PlaybackStatus::Playing) => {
                // The snapshot can jump across a short entry. Queue events own
                // track changes, while snapshots keep the latest clock current.
                if snapshot.track_index.is_some() && cursor != self.observed {
                    return;
                }
                let mut activity =
                    Activity::playing(id, track, player.position_at(&snapshot), now_ms());
                activity.queue_index = queue_index;
                activity.cursor = cursor;
                Some(activity)
            }
            (Some((id, track)), PlaybackStatus::Loading)
                if self.current.as_ref().is_some_and(|activity| {
                    activity.app_id == id
                        && activity.track_id == track.id
                        && activity.queue_index == queue_index
                }) =>
            {
                // Seeking restarts the decoder. Keep this track visible until
                // the first new playback position is available.
                return;
            }
            _ => None,
        };
        self.submit(next, false);
    }

    fn submit(&mut self, activity: Option<Activity>, handoff: bool) {
        if !handoff
            && match (&self.current, &activity) {
                (Some(current), Some(next)) => current.same_playback(next),
                (None, None) => true,
                _ => false,
            }
        {
            return;
        }
        self.current = activity.clone();
        let revoked = self
            .permission
            .as_ref()
            .map(|permission| permission.revoked.clone())
            .unwrap_or_default();
        let _ = self.requests.send(Update {
            activity,
            handoff,
            revoked,
        });
    }

    pub async fn shutdown(self) {
        if let Some(permission) = self.permission {
            permission.revoked.cancel();
        }
        drop(self.requests);
        let _ = self.task.await;
    }
}

fn publication_time(
    request: &Activity,
    last_sent: Option<&Activity>,
    next_attempt: Instant,
    refresh: Instant,
    now: Instant,
) -> Instant {
    match last_sent {
        Some(previous) if !previous.same_track(request) => now,
        Some(previous) if previous == request => next_attempt.max(refresh),
        _ => next_attempt,
    }
}

struct CoverLookup {
    request: Activity,
    task: JoinHandle<Option<String>>,
    revoked: CancellationToken,
}

impl CoverLookup {
    async fn completed(lookup: &mut Option<Self>) -> (Activity, Option<String>, bool) {
        let Some(lookup) = lookup else {
            return pending().await;
        };
        let artwork = (&mut lookup.task).await.ok().flatten();
        (
            lookup.request.clone(),
            artwork,
            lookup.revoked.is_cancelled(),
        )
    }
}

fn same_cover_request(left: &Activity, right: &Activity) -> bool {
    left.same_track(right) && left.cover == right.cover && left.cursor == right.cursor
}

async fn connection_event(connection: &mut Option<(String, Connection)>) -> Option<ipc::Event> {
    match connection {
        Some((_, client)) => client.event().await,
        None => pending().await,
    }
}

async fn write_activity(
    client: &mut Connection,
    request: &Activity,
    artwork: Option<&str>,
    handoff: bool,
    revoked: &CancellationToken,
) -> std::io::Result<Option<(Activity, Option<String>)>> {
    if let Some(url) = artwork
        && client
            .set_activity_if(Some(request.payload(Some(url))), || {
                !revoked.is_cancelled() && request.is_playing()
            })
            .await?
    {
        return Ok(Some((request.clone(), Some(url.to_owned()))));
    }
    // Metadata for a short track still goes out even if only the next track
    // can receive artwork. Refreshes by themselves cannot revive an old card.
    if client
        .set_activity_if(Some(request.payload(None)), || {
            !revoked.is_cancelled() && (handoff || request.is_playing())
        })
        .await?
    {
        Ok(Some((request.clone(), None)))
    } else {
        Ok(None)
    }
}

async fn publish(
    store: Store,
    mut requests: mpsc::UnboundedReceiver<Update>,
    mut connection: Option<(String, Connection)>,
    mut connect: impl AsyncFnMut(&str) -> std::io::Result<Connection>,
) {
    let Some(mut update) = requests.recv().await else {
        return;
    };
    let mut last_sent: Option<(Activity, Option<String>)> = None;
    let mut optional_artwork = false;
    let mut cover: Option<(CoverSource, Option<String>)> = None;
    let mut lookup = None;
    let mut next_attempt = Instant::now();
    let mut refresh = Instant::now();
    loop {
        if update.revoked.is_cancelled() && update.activity.take().is_some() {
            next_attempt = Instant::now();
        }
        let mut wake = None;
        if let Some(request) = &update.activity {
            if connection
                .as_ref()
                .is_some_and(|(id, _)| id != &request.app_id)
                && let Some((_, mut old)) = connection.take()
            {
                let _ = old.set_activity(None).await;
                last_sent = None;
                next_attempt = Instant::now();
            }
            let cached = cover
                .as_ref()
                .filter(|(source, _)| request.cover.as_ref() == Some(source));
            let artwork = cached
                .and_then(|(_, url)| url.as_deref())
                .filter(|_| request.is_playing());
            let previous = last_sent.as_ref().map(|(activity, _)| activity);
            let cover_changed = artwork.is_some()
                && last_sent.as_ref().is_some_and(|(previous, sent)| {
                    same_cover_request(previous, request) && sent.as_deref() != artwork
                });
            let now = Instant::now();
            let publish_at = publication_time(request, previous, next_attempt, refresh, now);
            let needs_write = (request.is_playing() || update.handoff)
                && (now >= publish_at || connection.is_some() && (update.handoff || cover_changed));
            if needs_write {
                if connection.is_none() {
                    let result = tokio::select! {
                        biased;
                        _ = update.revoked.cancelled() => continue,
                        result = connect(&request.app_id) => result,
                    };
                    match result {
                        Ok(client) => connection = Some((request.app_id.clone(), client)),
                        Err(_) => next_attempt = Instant::now() + RECONNECT_INTERVAL,
                    }
                }
                if let Some((_, client)) = &mut connection {
                    match write_activity(client, request, artwork, update.handoff, &update.revoked)
                        .await
                    {
                        Ok(Some(sent)) => {
                            optional_artwork = cover_changed && !update.handoff && sent.1.is_some();
                            last_sent = Some(sent);
                            next_attempt = Instant::now() + UPDATE_INTERVAL;
                            refresh = Instant::now() + REFRESH_INTERVAL;
                        }
                        Ok(None) => {}
                        Err(_) => {
                            connection = None;
                            last_sent = None;
                            next_attempt = Instant::now() + RECONNECT_INTERVAL;
                        }
                    }
                }
                update.handoff = false;
            }
            if request.is_playing() && !update.revoked.is_cancelled() {
                // A single background lookup bounds file and database work.
                if lookup.is_none()
                    && cached.is_none()
                    && last_sent
                        .as_ref()
                        .is_some_and(|(sent, _)| same_cover_request(sent, request))
                    && let Some(source) = request.cover.clone()
                {
                    let store = store.clone();
                    lookup = Some(CoverLookup {
                        request: request.clone(),
                        task: tokio::task::spawn_blocking(move || source.artwork(&store)),
                        revoked: update.revoked.clone(),
                    });
                }
                let now = Instant::now();
                wake = Some(publication_time(
                    request,
                    last_sent.as_ref().map(|(sent, _)| sent),
                    next_attempt,
                    refresh,
                    now,
                ));
            }
        } else if last_sent.take().is_some()
            && let Some((_, client)) = &mut connection
        {
            if client.set_activity(None).await.is_err() {
                connection = None;
            }
            optional_artwork = false;
            next_attempt = Instant::now();
        }

        tokio::select! {
            biased;
            _ = update.revoked.cancelled(), if update.activity.is_some() => {},
            incoming = requests.recv() => match incoming {
                Some(incoming) => update = incoming,
                None => break,
            },
            event = connection_event(&mut connection) => {
                if let Some((_, client)) = &mut connection
                    && client.respond(event, optional_artwork).await.is_err()
                {
                    connection = None;
                    last_sent = None;
                    next_attempt = Instant::now() + RECONNECT_INTERVAL;
                }
            }
            (resolved, artwork, revoked) = CoverLookup::completed(&mut lookup) => {
                lookup = None;
                if !revoked && update.activity.as_ref().is_some_and(|current| {
                    current.is_playing() && same_cover_request(&resolved, current)
                }) && let Some(source) = resolved.cover {
                    cover = Some((source, artwork));
                }
            }
            _ = async {
                match wake {
                    Some(wake) => tokio::time::sleep_until(wake).await,
                    None => pending().await,
                }
            } => {}
        }
    }
    if last_sent.is_some()
        && let Some((_, mut client)) = connection
    {
        let _ = client.set_activity(None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_tracks_bypass_the_update_interval_without_bypassing_reconnect_backoff() {
        let track = LibraryTrack {
            id: "first".into(),
            ..LibraryTrack::default()
        };
        let mut first = Activity::playing("fixture-app", &track, 0.0, 10_000);
        first.queue_index = Some(0);
        let mut next = Activity::playing(
            "fixture-app",
            &LibraryTrack {
                id: "next".into(),
                duration: 2.0,
                ..LibraryTrack::default()
            },
            0.5,
            10_750,
        );
        next.queue_index = Some(1);

        let sent = Instant::now();
        let handoff = sent + Duration::from_millis(750);
        let throttled = sent + UPDATE_INTERVAL;
        let refresh = sent + REFRESH_INTERVAL;
        assert_eq!(
            publication_time(&next, Some(&first), throttled, refresh, handoff),
            handoff
        );
        let mut repeated = first.clone();
        repeated.queue_index = Some(2);
        assert_eq!(
            publication_time(&repeated, Some(&first), throttled, refresh, handoff),
            handoff
        );
        assert!(!first.same_playback(&repeated));
        let mut sought = first.clone();
        sought.start_ms -= 2_000;
        assert_eq!(
            publication_time(&sought, Some(&first), throttled, refresh, handoff),
            throttled
        );
        assert_eq!(
            publication_time(&first, Some(&first), throttled, refresh, handoff),
            refresh
        );
        let reconnect = handoff + RECONNECT_INTERVAL;
        assert_eq!(
            publication_time(&next, None, reconnect, refresh, handoff),
            reconnect
        );
    }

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
        assert_eq!(payload["name"], "MusicDL");
        assert_eq!(payload["type"], 2);
        assert_eq!(payload["status_display_type"], 1);
        assert_eq!(payload["details"], "Thì Thầm");
        assert_eq!(payload["state"], "EREN; Higo");
        assert_eq!(payload["timestamps"], json!({"start": 970, "end": 1150}));
        assert_eq!(
            payload["assets"],
            json!({"large_image": "https://i.scdn.co/image/fixture"})
        );
        assert_eq!(sought.payload(None)["timestamps"]["start"], 920);
        assert!(!payload.to_string().contains("/local/"));
        assert!(start.payload(None).get("assets").is_none());
    }

    #[test]
    fn status_uses_the_app_name_when_the_artist_is_unknown() {
        let track = LibraryTrack {
            artist: "  ".into(),
            album: "Fixture album".into(),
            ..LibraryTrack::default()
        };
        let payload = Activity::playing("fixture-app", &track, 0.0, 1_000).payload(None);
        assert_eq!(payload["status_display_type"], 0);
        assert_eq!(payload["name"], "MusicDL");
        assert!(payload.get("state").is_none());
    }

    #[test]
    fn the_card_shows_the_artist_under_the_title_with_or_without_artwork() {
        let track = LibraryTrack {
            title: "Fixture song".into(),
            artist: "Fixture artist".into(),
            album: "Fixture song".into(),
            ..LibraryTrack::default()
        };
        let activity = Activity::playing("fixture-app", &track, 0.0, 1_000);
        let initial = activity.payload(None);
        let with_artwork = activity.payload(Some("https://i.scdn.co/image/fixture"));
        for payload in [&initial, &with_artwork] {
            assert_eq!(payload["status_display_type"], 1);
            assert_eq!(payload["state"], "Fixture artist");
            assert_eq!(payload["details"], "Fixture song");
        }
        assert!(initial.get("assets").is_none());
        assert_eq!(
            with_artwork["assets"],
            json!({"large_image": "https://i.scdn.co/image/fixture"})
        );
    }

    #[test]
    fn a_long_title_is_truncated_at_a_unicode_boundary() {
        let track = LibraryTrack {
            title: "界".repeat(60),
            ..LibraryTrack::default()
        };
        let payload = Activity::playing("fixture-app", &track, 0.0, 1_000).payload(None);
        assert_eq!(payload["details"], "界".repeat(42));
    }

    #[test]
    fn limits_artwork_to_known_public_https_hosts() {
        for public in [
            "https://i.ytimg.com/vi/fixture/hqdefault.jpg",
            "https://i.scdn.co/image/fixture",
            "https://image-cdn-ak.spotifycdn.com/image/fixture",
            "https://image-cdn-fa.spotifycdn.com/image/fixture",
        ] {
            assert_eq!(
                public_cover(&format!("{public}?value=private")),
                Some(public.into())
            );
        }
        assert!(public_cover("https://localhost/cover").is_none());
        assert!(public_cover("https://i.scdn.co.example/cover").is_none());
        assert!(public_cover("https://user@i.scdn.co/image/a").is_none());
        assert!(public_cover("http://i.scdn.co/image/a").is_none());
        assert!(public_cover("https://open.spotifycdn.com/image/a").is_none());
        assert!(public_cover("https://image-cdn-fa.spotifycdn.com.example/image/a").is_none());
        assert!(public_cover("https://image-cdn-ak.spotifycdn.com:8443/image/a").is_none());
        assert!(public_cover("https://image-cdn-ak.spotifycdn.com/other/a").is_none());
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
        let mut cover = CoverSource {
            path: path.clone(),
            hash: musicdl_core::safety::hash_file(&file)?,
            size: metadata.len(),
        };
        let store = Store::open(root.path().join("library.sqlite"))?;
        let add_job =
            |id: &str, output: &str, hash: &str, url: &str| -> musicdl_core::error::Result<()> {
                store.add_job(&Job {
                    id: id.into(),
                    format: "mp3".into(),
                    status: "completed".into(),
                    track: Track {
                        key: id.into(),
                        artwork_url: Some(url.into()),
                        ..Track::default()
                    },
                    ..Job::default()
                })?;
                store.update_job(
                    id,
                    &JobPatch {
                        output_path: output.to_owned().into(),
                        file_hash: hash.to_owned().into(),
                        ..JobPatch::default()
                    },
                )?;
                Ok(())
            };
        let new_url = "https://i.scdn.co/image/current";
        add_job("current", &path, &cover.hash, new_url)?;
        add_job("previous", &path, "old-file", "https://i.scdn.co/image/old")?;
        assert_eq!(cover.artwork(&store).as_deref(), Some(new_url));

        let new_path = root.path().join("organized.mp3");
        fs::rename(&file, &new_path)?;
        cover.path = new_path.to_string_lossy().into_owned();
        assert_eq!(cover.artwork(&store).as_deref(), Some(new_url));

        // A cross-filesystem move can assign a new modification time to identical bytes.
        fs::OpenOptions::new()
            .write(true)
            .open(&new_path)?
            .set_modified(std::time::UNIX_EPOCH)?;
        assert_eq!(cover.artwork(&store).as_deref(), Some(new_url));

        let earlier_copy = root.path().join("previous-copy.mp3");
        add_job(
            "same-cover-with-query",
            &earlier_copy.to_string_lossy(),
            &cover.hash,
            "https://i.scdn.co/image/current?size=640",
        )?;
        assert_eq!(cover.artwork(&store).as_deref(), Some(new_url));

        fs::write(&new_path, b"news")?;
        assert_eq!(cover.artwork(&store), None);

        fs::write(&new_path, b"song")?;
        let other_path = root.path().join("other.mp3");
        add_job(
            "different-cover",
            &other_path.to_string_lossy(),
            &cover.hash,
            "https://i.scdn.co/image/other",
        )?;
        assert_eq!(cover.artwork(&store), None);
        Ok(())
    }
}
