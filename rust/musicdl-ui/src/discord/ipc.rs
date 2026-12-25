use serde_json::{Value, json};
use std::{
    future::poll_fn,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, WriteHalf, split},
    sync::mpsc,
    task::JoinHandle,
    time::timeout,
};

#[cfg(unix)]
type Socket = tokio::net::UnixStream;
#[cfg(windows)]
type Socket = tokio::net::windows::named_pipe::NamedPipeClient;

const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;
const TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET_TIMEOUT: Duration = Duration::from_millis(450);
const MAX_FRAME: u32 = 64 * 1024;

pub(super) struct Connection {
    writer: WriteHalf<Socket>,
    inbound: mpsc::Receiver<Event>,
    reader: JoinHandle<()>,
    nonce: u64,
}

pub(super) enum Event {
    Ping(Vec<u8>),
    Rejected(u64),
}

impl Connection {
    pub async fn connect(id: &str) -> io::Result<Self> {
        let handshake = serde_json::to_vec(&json!({"v": 1, "client_id": id}))?;
        timeout(CONNECT_TIMEOUT, async {
            for path in socket_paths() {
                let attempt = timeout(SOCKET_TIMEOUT, async {
                    let mut socket = open_socket(&path).await?;
                    write_frame(&mut socket, 0, &handshake).await?;
                    wait_for_ready(&mut socket).await?;
                    Ok::<_, io::Error>(Self::established(socket))
                })
                .await;
                if let Ok(Ok(connection)) = attempt {
                    return Ok(connection);
                }
            }
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Discord Desktop did not accept the connection.",
            ))
        })
        .await?
    }

    fn established(socket: Socket) -> Self {
        let (reader, writer) = split(socket);
        let (sender, inbound) = mpsc::channel(16);
        let reader = tokio::spawn(read_events(reader, sender));
        Self {
            writer,
            inbound,
            reader,
            nonce: 0,
        }
    }

    pub async fn set_activity(&mut self, activity: Option<Value>) -> io::Result<()> {
        self.set_activity_if(activity, || true).await.map(|_| ())
    }

    pub async fn set_activity_if(
        &mut self,
        activity: Option<Value>,
        send: impl Fn() -> bool,
    ) -> io::Result<bool> {
        self.nonce = self.nonce.wrapping_add(1);
        let nonce = self.nonce.to_string();
        let payload = serde_json::to_vec(&json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity },
            "nonce": nonce,
        }))?;
        // Nonces identify replies, but a delayed reply must not serialize
        // writes for unrelated track changes.
        timeout(
            TIMEOUT,
            write_frame_if(&mut self.writer, FRAME, &payload, send),
        )
        .await?
    }

    pub async fn event(&mut self) -> Option<Event> {
        self.inbound.recv().await
    }

    pub async fn respond(
        &mut self,
        event: Option<Event>,
        optional_artwork: bool,
    ) -> io::Result<()> {
        match event {
            Some(Event::Ping(payload)) => {
                timeout(TIMEOUT, write_frame(&mut self.writer, PONG, &payload)).await?
            }
            Some(Event::Rejected(nonce)) if nonce == self.nonce && !optional_artwork => {
                Err(io::Error::other("Discord rejected the activity request."))
            }
            Some(Event::Rejected(_)) => Ok(()),
            None => Err(io::Error::other("Discord closed its connection.")),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn wait_for_ready(socket: &mut Socket) -> io::Result<()> {
    loop {
        let (opcode, payload) = read_frame(socket).await?;
        match opcode {
            PING => write_frame(socket, PONG, &payload).await?,
            CLOSE => return Err(io::Error::other("Discord closed its connection.")),
            FRAME => {
                let reply: Value = serde_json::from_slice(&payload)?;
                if reply["cmd"] == "DISPATCH" {
                    match reply["evt"].as_str() {
                        Some("READY") => return Ok(()),
                        Some("ERROR") => {
                            return Err(io::Error::other("Discord rejected the handshake."));
                        }
                        _ => (),
                    }
                }
            }
            _ => {}
        }
    }
}

async fn read_events(mut reader: impl AsyncReadExt + Unpin, sender: mpsc::Sender<Event>) {
    while let Ok((opcode, payload)) = read_frame(&mut reader).await {
        let event = match opcode {
            PING => Event::Ping(payload),
            CLOSE => break,
            FRAME => {
                let Ok(reply) = serde_json::from_slice::<Value>(&payload) else {
                    break;
                };
                if reply["evt"] != "ERROR" {
                    continue;
                }
                let Some(nonce) = reply["nonce"].as_str().and_then(|nonce| nonce.parse().ok())
                else {
                    continue;
                };
                Event::Rejected(nonce)
            }
            _ => continue,
        };
        if sender.send(event).await.is_err() {
            break;
        }
    }
}

async fn read_frame(stream: &mut (impl AsyncReadExt + Unpin)) -> io::Result<(u32, Vec<u8>)> {
    let opcode = stream.read_u32_le().await?;
    let length = stream.read_u32_le().await?;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Discord frame too large.",
        ));
    }
    let mut body = vec![0; length as usize];
    stream.read_exact(&mut body).await?;
    Ok((opcode, body))
}

async fn write_frame(
    stream: &mut (impl AsyncWriteExt + Unpin),
    opcode: u32,
    body: &[u8],
) -> io::Result<()> {
    write_frame_if(stream, opcode, body, || true)
        .await
        .map(|_| ())
}

async fn write_frame_if(
    stream: &mut (impl AsyncWriteExt + Unpin),
    opcode: u32,
    body: &[u8],
    send: impl Fn() -> bool,
) -> io::Result<bool> {
    let mut frame = Vec::with_capacity(8 + body.len());
    frame.extend(opcode.to_le_bytes());
    frame.extend((body.len() as u32).to_le_bytes());
    frame.extend(body);
    let written = poll_fn(|cx| {
        if !send() {
            return Poll::Ready(Ok(None));
        }
        Pin::new(&mut *stream)
            .poll_write(cx, &frame)
            .map(|result| result.map(Some))
    })
    .await?;
    match written {
        None => Ok(false),
        Some(0) => Err(io::Error::from(io::ErrorKind::WriteZero)),
        Some(written) => {
            // After the first byte, finish the frame to keep the stream readable.
            stream.write_all(&frame[written..]).await?;
            Ok(true)
        }
    }
}

#[cfg(unix)]
fn socket_paths() -> impl Iterator<Item = PathBuf> {
    use std::{collections::HashSet, env};
    let mut visited = HashSet::new();
    ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .chain(std::iter::once(PathBuf::from("/tmp")))
        .flat_map(|root| {
            [
                root.clone(),
                root.join("app/com.discordapp.Discord"),
                root.join("snap.discord"),
            ]
        })
        .filter(move |directory| visited.insert(directory.clone()))
        .flat_map(|directory| {
            (0..10).map(move |index| directory.join(format!("discord-ipc-{index}")))
        })
}

#[cfg(unix)]
async fn open_socket(path: &Path) -> io::Result<Socket> {
    Socket::connect(path).await
}

#[cfg(windows)]
fn socket_paths() -> impl Iterator<Item = PathBuf> {
    (0..10).map(|index| PathBuf::from(format!(r"\\.\pipe\discord-ipc-{index}")))
}

#[cfg(windows)]
async fn open_socket(path: &Path) -> io::Result<Socket> {
    tokio::net::windows::named_pipe::ClientOptions::new().open(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use super::super::{Activity, Presence, Update, publish};
    use crate::player::Player;
    use musicdl_core::{
        error::Result,
        safety::hash_file,
        settings::Settings,
        store::{JobPatch, Store},
        types::{Job, LibraryTrack, Track},
    };
    use std::collections::VecDeque;
    use tokio::sync::oneshot;
    use tokio_util::sync::CancellationToken;

    fn cover_fixture(store: &Store, root: &Path, title: &str, url: &str) -> Result<Activity> {
        let file = root.join(title);
        std::fs::write(&file, title.as_bytes())?;
        let hash = hash_file(&file)?;
        let path = file.to_string_lossy().into_owned();
        store.add_job(&Job {
            id: title.into(),
            format: "mp3".into(),
            status: "completed".into(),
            track: Track {
                key: title.into(),
                artwork_url: Some(url.into()),
                ..Track::default()
            },
            ..Job::default()
        })?;
        store.update_job(
            title,
            &JobPatch {
                output_path: path.clone().into(),
                file_hash: hash.clone().into(),
                ..JobPatch::default()
            },
        )?;
        Ok(Activity::playing(
            "fixture-app",
            &LibraryTrack {
                id: title.into(),
                path,
                title: title.into(),
                artist: "Fixture artist".into(),
                size: title.len() as u64,
                hash: Some(hash),
                ..LibraryTrack::default()
            },
            0.0,
            1000,
        ))
    }

    async fn hold_store(
        store: &Store,
    ) -> (oneshot::Sender<()>, tokio::task::JoinHandle<Result<()>>) {
        let (holding, entered) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let store = store.clone();
        let task = tokio::task::spawn_blocking(move || {
            store.transaction(|_| {
                holding.send(()).unwrap();
                let _ = wait.blocking_recv();
                Ok(())
            })
        });
        entered.await.expect("fixture transaction started");
        (release, task)
    }

    async fn next_request(socket: &mut Socket) -> Value {
        let (opcode, bytes) = timeout(Duration::from_secs(2), read_frame(socket))
            .await
            .expect("activity should arrive before the artwork lookup is released")
            .expect("Discord frame");
        assert_eq!(opcode, FRAME);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["cmd"], "SET_ACTIVITY");
        body
    }

    async fn next_activity(socket: &mut Socket) -> Value {
        next_request(socket).await["args"]["activity"].clone()
    }

    fn track_activity(index: usize, title: &str) -> Activity {
        let mut track = Activity::playing(
            "fixture-app",
            &LibraryTrack {
                id: title.into(),
                title: title.into(),
                ..LibraryTrack::default()
            },
            0.0,
            1000,
        );
        track.queue_index = Some(index);
        track
    }

    #[tokio::test]
    async fn slow_artwork_does_not_delay_tracks_or_publish_an_old_cover() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let store = Store::open(profile.path().join("test.sqlite"))?;
        let a = cover_fixture(
            &store,
            profile.path(),
            "first",
            "https://image-cdn-ak.spotifycdn.com/image/first",
        )?;
        let b = cover_fixture(
            &store,
            profile.path(),
            "short",
            "https://i.scdn.co/image/short",
        )?;
        let c = cover_fixture(
            &store,
            profile.path(),
            "next",
            "https://image-cdn-fa.spotifycdn.com/image/next",
        )?;

        let (client, mut server) = Socket::pair()?;
        let (desired, requests) = mpsc::unbounded_channel();
        desired
            .send(Update {
                activity: Some(a),
                handoff: true,
                revoked: CancellationToken::new(),
            })
            .ok()
            .unwrap();
        let (release, blocker) = hold_store(&store).await;
        let publisher = tokio::spawn(publish(
            store.clone(),
            requests,
            Some(("fixture-app".into(), Connection::established(client))),
            Connection::connect,
        ));

        let first = next_activity(&mut server).await;
        assert_eq!(first["details"], "first");
        assert_eq!(first["state"], "Fixture artist");
        assert!(first.get("assets").is_none());
        release.send(()).unwrap();
        blocker.await.unwrap()?;
        let upgraded = next_activity(&mut server).await;
        assert_eq!(upgraded["details"], "first");
        assert_eq!(upgraded["timestamps"], first["timestamps"]);
        assert_eq!(
            upgraded["assets"]["large_image"],
            "https://image-cdn-ak.spotifycdn.com/image/first"
        );

        let (release, blocker) = hold_store(&store).await;
        desired
            .send(Update {
                activity: Some(b),
                handoff: true,
                revoked: CancellationToken::new(),
            })
            .ok()
            .unwrap();
        let short = next_activity(&mut server).await;
        assert_eq!(short["details"], "short");
        assert!(short.get("assets").is_none());
        tokio::task::yield_now().await;

        desired
            .send(Update {
                activity: Some(c),
                handoff: true,
                revoked: CancellationToken::new(),
            })
            .ok()
            .unwrap();
        let next = next_activity(&mut server).await;
        assert_eq!(next["details"], "next");
        assert!(next.get("assets").is_none());
        release.send(()).unwrap();
        blocker.await.unwrap()?;
        let upgraded = next_activity(&mut server).await;
        assert_eq!(upgraded["details"], "next");
        assert_eq!(
            upgraded["assets"]["large_image"],
            "https://image-cdn-fa.spotifycdn.com/image/next"
        );

        drop(desired);
        assert!(next_activity(&mut server).await.is_null());
        publisher.await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn writes_every_handoff_before_discord_replies() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let store = Store::open(profile.path().join("test.sqlite"))?;
        let (client, mut server) = Socket::pair()?;
        let (desired, requests) = mpsc::unbounded_channel();
        let publisher = tokio::spawn(publish(
            store,
            requests,
            Some(("fixture-app".into(), Connection::established(client))),
            Connection::connect,
        ));
        for (index, title) in ["first", "short", "next"].into_iter().enumerate() {
            desired
                .send(Update {
                    activity: Some(track_activity(index, title)),
                    handoff: true,
                    revoked: CancellationToken::new(),
                })
                .ok()
                .unwrap();
        }
        let mut replies = Vec::new();
        timeout(Duration::from_millis(500), async {
            for title in ["first", "short", "next"] {
                let request = next_request(&mut server).await;
                assert_eq!(request["args"]["activity"]["details"], title);
                replies.push(json!({"nonce": request["nonce"], "cmd": "SET_ACTIVITY"}));
            }
        })
        .await
        .expect("all three writes must precede replies");
        for reply in replies.into_iter().rev() {
            write_frame(&mut server, FRAME, &serde_json::to_vec(&reply).unwrap()).await?;
        }
        drop(desired);
        assert!(next_activity(&mut server).await.is_null());
        publisher.await.unwrap();
        Ok(())
    }

    #[tokio::test]
    async fn disabling_presence_during_connection_discards_the_pending_tracks() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let store = Store::open(profile.path().join("test.sqlite"))?;
        let (old_client, mut old_server) = Socket::pair()?;
        let (new_client, mut new_server) = Socket::pair()?;
        let (started, old_started) = oneshot::channel();
        let (mut release_old, old_ready) = oneshot::channel();
        let (restarted, new_started) = oneshot::channel();
        let (release_new, new_ready) = oneshot::channel();
        let mut attempts = VecDeque::from([
            (old_client, started, old_ready),
            (new_client, restarted, new_ready),
        ]);
        let (requests, receiver) = mpsc::unbounded_channel();
        let task = tokio::spawn(publish(store, receiver, None, async move |id: &str| {
            assert_eq!(id, "fixture-app");
            let (client, started, ready) = attempts.pop_front().expect("fake connection attempt");
            started.send(()).unwrap();
            ready.await.unwrap();
            Ok(Connection::established(client))
        }));
        let mut presence = Presence {
            requests,
            task,
            development_id: None,
            current: None,
            observed: None,
            permission: None,
        };
        let mut settings = Settings {
            discord_presence: true,
            discord_application_id: Some("fixture-app".into()),
            ..Settings::default()
        };
        let player = Player::new("ffmpeg".into());
        presence.sync(&settings, &player);
        presence.submit(Some(track_activity(0, "private first")), true);
        timeout(Duration::from_secs(1), old_started)
            .await
            .unwrap()
            .unwrap();
        presence.submit(Some(track_activity(1, "private short")), true);

        settings.discord_presence = false;
        presence.sync(&settings, &player);
        settings.discord_presence = true;
        presence.sync(&settings, &player);
        for (index, title) in ["first", "short", "next"].into_iter().enumerate() {
            presence.submit(Some(track_activity(index, title)), true);
        }
        timeout(Duration::from_secs(1), release_old.closed())
            .await
            .expect("turning presence off cancels the blocked handshake");
        let mut discarded = Vec::new();
        old_server.read_to_end(&mut discarded).await?;
        assert!(discarded.is_empty());
        timeout(Duration::from_secs(1), new_started)
            .await
            .unwrap()
            .unwrap();
        release_new.send(()).unwrap();
        for title in ["first", "short", "next"] {
            assert_eq!(next_activity(&mut new_server).await["details"], title);
        }
        tokio::join!(presence.shutdown(), async {
            assert!(next_activity(&mut new_server).await.is_null());
        });
        Ok(())
    }

    #[tokio::test]
    async fn expired_artwork_is_not_written_when_a_blocked_socket_becomes_ready() -> Result<()> {
        use std::{cell::Cell, future::Future};
        let (mut writer, mut reader) = tokio::io::duplex(1);
        writer.write_all(b"x").await?;
        let playing = Cell::new(true);
        {
            let mut write =
                std::pin::pin!(write_frame_if(&mut writer, FRAME, b"cover", || playing.get()));
            poll_fn(|cx| {
                assert!(write.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            playing.set(false);
            assert_eq!(reader.read_u8().await?, b'x');
            assert!(!write.await?);
        }
        writer.shutdown().await?;
        let mut remaining = Vec::new();
        reader.read_to_end(&mut remaining).await?;
        assert!(remaining.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn frames_listening_and_clear_and_answers_ping() {
        let (client, mut server) = Socket::pair().unwrap();
        let mut connection = Connection::established(client);
        let request = json!({"type": 2, "details": "Song", "state": "Artist"});
        let expected = request.clone();
        let verify = async {
            for activity in [expected, Value::Null] {
                let (opcode, body) = read_frame(&mut server).await.unwrap();
                assert_eq!(opcode, FRAME);
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["cmd"], "SET_ACTIVITY");
                assert_eq!(body["args"]["activity"], activity);
                write_frame(&mut server, PING, b"alive").await.unwrap();
                assert_eq!(
                    read_frame(&mut server).await.unwrap(),
                    (PONG, b"alive".to_vec())
                );
                let ack =
                    serde_json::to_vec(&json!({"nonce": body["nonce"], "cmd": "SET_ACTIVITY"}))
                        .unwrap();
                write_frame(&mut server, FRAME, &ack).await.unwrap();
            }
        };
        let send = async {
            connection.set_activity(Some(request)).await.unwrap();
            let event = connection.event().await;
            connection.respond(event, false).await.unwrap();
            connection.set_activity(None).await.unwrap();
            let event = connection.event().await;
            connection.respond(event, false).await.unwrap();
        };
        tokio::join!(verify, send);
    }
}
