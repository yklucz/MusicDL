use serde_json::{Value, json};
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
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
    socket: Socket,
    nonce: u64,
}

impl Connection {
    pub async fn connect(id: &str) -> io::Result<Self> {
        let handshake = serde_json::to_vec(&json!({"v": 1, "client_id": id}))?;
        timeout(CONNECT_TIMEOUT, async {
            for path in socket_paths() {
                let attempt = timeout(SOCKET_TIMEOUT, async {
                    let mut socket = open_socket(&path).await?;
                    write_frame(&mut socket, 0, &handshake).await?;
                    let mut connection = Self { socket, nonce: 0 };
                    connection.wait_for("DISPATCH", Some("READY")).await?;
                    Ok::<_, io::Error>(connection)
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

    pub async fn set_activity(&mut self, activity: Option<Value>) -> io::Result<()> {
        self.nonce = self.nonce.wrapping_add(1);
        let nonce = self.nonce.to_string();
        let payload = serde_json::to_vec(&json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity },
            "nonce": nonce,
        }))?;
        timeout(TIMEOUT, async {
            write_frame(&mut self.socket, FRAME, &payload).await?;
            self.wait_for(&nonce, None).await
        })
        .await?
    }

    async fn wait_for(&mut self, expected: &str, event: Option<&str>) -> io::Result<()> {
        loop {
            let (opcode, payload) = read_frame(&mut self.socket).await?;
            match opcode {
                PING => write_frame(&mut self.socket, PONG, &payload).await?,
                CLOSE => return Err(io::Error::other("Discord closed its connection.")),
                FRAME => {
                    let reply: Value = serde_json::from_slice(&payload)?;
                    let evt = reply["evt"].as_str();
                    let matched = if let Some(event) = event {
                        reply["cmd"].as_str() == Some(expected)
                            && matches!(evt, Some(value) if value == event || value == "ERROR")
                    } else {
                        reply["nonce"].as_str() == Some(expected)
                    };
                    if matched {
                        if evt == Some("ERROR") {
                            return Err(io::Error::other("Discord rejected the activity request."));
                        }
                        return Ok(());
                    }
                }
                _ => {}
            }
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
    stream.write_u32_le(opcode).await?;
    stream.write_u32_le(body.len() as u32).await?;
    stream.write_all(body).await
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

    #[tokio::test]
    async fn frames_listening_and_clear_and_answers_ping() {
        let (client, mut server) = Socket::pair().unwrap();
        let mut connection = Connection {
            socket: client,
            nonce: 0,
        };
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
            connection.set_activity(None).await.unwrap();
        };
        tokio::join!(verify, send);
    }
}
