use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::env;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    runtime::Handle,
    sync::watch,
    time::{sleep, timeout},
};

#[cfg(unix)]
use tokio::net::UnixStream as Socket;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient as Socket};

const DEFAULT_CLIENT_ID: &str = "1059572226942304356";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(10);
const MAX_FRAME: usize = 1 << 20;
const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub enabled: bool,
    pub track: Option<Track>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            enabled: true,
            track: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Track {
    pub title: String,
    pub author: String,
    pub artwork_url: String,
    pub permalink_url: String,
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Disabled,
    Waiting,
    Connected,
    Rejected,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "Discord выключен",
            Self::Waiting => "Ожидание запуска Discord",
            Self::Connected => "Discord подключён",
            Self::Rejected => "Discord не принял статус",
        }
    }
}

pub fn spawn(
    client_id: String,
    enabled: bool,
    runtime: &Handle,
) -> (watch::Sender<Snapshot>, watch::Receiver<Status>) {
    let (updates, receiver) = watch::channel(Snapshot {
        enabled,
        track: None,
    });
    let (status, statuses) = watch::channel(if enabled {
        Status::Waiting
    } else {
        Status::Disabled
    });
    runtime.spawn(run(client_id, receiver, status));
    (updates, statuses)
}

async fn run(
    client_id: String,
    mut updates: watch::Receiver<Snapshot>,
    status: watch::Sender<Status>,
) {
    let client_id = if client_id.is_empty() {
        DEFAULT_CLIENT_ID
    } else {
        &client_id
    };
    let paths = socket_paths();
    while updates.has_changed().is_ok() {
        if !updates.borrow_and_update().enabled {
            report(&status, Status::Disabled);
            if updates.changed().await.is_err() {
                return;
            }
            continue;
        }

        match timeout(CONNECT_TIMEOUT, connect(client_id, &paths)).await {
            Ok(Ok(connection)) => {
                report(&status, Status::Connected);
                if connected(connection, &mut updates, &status).await.is_ok() {
                    continue;
                }
                report(&status, Status::Waiting);
            }
            Ok(Err(failure)) => report(&status, failure),
            Err(_) => report(&status, Status::Waiting),
        }

        let retry = sleep(RETRY_DELAY);
        tokio::pin!(retry);
        while updates.borrow_and_update().enabled {
            tokio::select! {
                _ = &mut retry => break,
                result = updates.changed() => {
                    if result.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn report(status: &watch::Sender<Status>, value: Status) {
    status.send_if_modified(|current| {
        let modified = *current != value;
        *current = value;
        modified
    });
}

async fn connect(client_id: &str, paths: &[PathBuf]) -> Result<Connection, Status> {
    let mut failure = Status::Waiting;
    for path in paths {
        let Ok(Ok(socket)) = timeout(IO_TIMEOUT, open(path)).await else {
            continue;
        };
        let mut connection = Connection::new(socket);
        let handshake = async {
            connection
                .send_json(HANDSHAKE, json!({"v": 1, "client_id": client_id}))
                .await?;
            let (opcode, data) = connection.read_frame().await?;
            let event: Value = serde_json::from_slice(&data)?;
            Ok::<_, anyhow::Error>(opcode == FRAME && event["evt"] == "READY")
        };
        match timeout(IO_TIMEOUT, handshake).await {
            Ok(Ok(true)) => return Ok(connection),
            Ok(Ok(false)) => failure = Status::Rejected,
            _ => {}
        }
    }
    Err(failure)
}

async fn connected(
    mut connection: Connection,
    updates: &mut watch::Receiver<Snapshot>,
    status: &watch::Sender<Status>,
) -> Result<()> {
    let mut last: Option<Option<Activity>> = None;
    let mut nonce = 0_u64;
    loop {
        let snapshot = updates.borrow_and_update().clone();
        if !snapshot.enabled || updates.has_changed().is_err() {
            let _ = timeout(IO_TIMEOUT, connection.set_activity(nonce, Value::Null)).await;
            return Ok(());
        }

        let activity = Activity::from_track(snapshot.track);
        if last
            .as_ref()
            .is_none_or(|previous| activity_changed(previous.as_ref(), activity.as_ref()))
        {
            let payload = activity
                .as_ref()
                .map_or_else(idle_activity, Activity::payload);
            let accepted = timeout(IO_TIMEOUT, connection.set_activity(nonce, payload)).await??;
            nonce = nonce.wrapping_add(1);
            last = Some(activity);
            report(
                status,
                if accepted {
                    Status::Connected
                } else {
                    Status::Rejected
                },
            );
        }

        tokio::select! {
            _ = updates.changed() => {}
            frame = connection.read_frame() => {
                let (opcode, data) = frame?;
                match opcode {
                    CLOSE => bail!("Discord disconnected"),
                    PING => timeout(IO_TIMEOUT, connection.send_frame(PONG, &data)).await??,
                    _ => {}
                }
            }
        }
    }
}

struct Activity {
    title: String,
    author: String,
    artwork: String,
    permalink: String,
    paused: bool,
    timing: Option<(u64, u64)>,
}

impl Activity {
    fn from_track(track: Option<Track>) -> Option<Self> {
        let track = track?;
        let timing = if !track.paused && track.duration.is_finite() && track.duration >= 1.0 {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let position = track.position.clamp(0.0, track.duration);
            Some((
                now.saturating_sub(Duration::from_secs(position as u64))
                    .as_secs(),
                track.duration as u64,
            ))
        } else {
            None
        };
        Some(Self {
            title: track.title,
            author: track.author,
            artwork: track.artwork_url,
            permalink: track.permalink_url,
            paused: track.paused,
            timing,
        })
    }

    fn payload(&self) -> Value {
        let title = if self.title.trim().is_empty() {
            "Без названия".into()
        } else {
            field(&self.title)
        };
        let author = match (self.paused, self.author.trim()) {
            (true, "") => "Пауза".into(),
            (true, author) => field(&format!("Пауза · {author}")),
            (false, author) => field(author),
        };
        let mut activity = json!({"type": 2, "status_display_type": 2, "details": title});
        if !author.is_empty() {
            activity["state"] = json!(author);
        }
        if self.artwork.starts_with("https://") {
            activity["assets"] = json!({
                "large_image": self.artwork.replacen("-large.", "-t300x300.", 1),
                "large_text": title,
            });
        }
        if self.permalink.starts_with("https://soundcloud.com/") {
            activity["buttons"] = json!([
                {"label": "Открыть в SoundCloud", "url": self.permalink},
            ]);
        }
        if let Some((start, duration)) = self.timing {
            activity["timestamps"] = json!({"start": start, "end": start.saturating_add(duration)});
        }
        activity
    }
}

fn idle_activity() -> Value {
    json!({"type": 2, "details": "Выбирает музыку", "state": "SoundCloud"})
}

fn activity_changed(previous: Option<&Activity>, current: Option<&Activity>) -> bool {
    let (Some(previous), Some(current)) = (previous, current) else {
        return previous.is_some() != current.is_some();
    };
    let time_changed = match (previous.timing, current.timing) {
        (Some((before, length)), Some((after, new_length))) => {
            before.abs_diff(after) > 1 || length != new_length
        }
        (before, after) => before != after,
    };
    previous.title != current.title
        || previous.author != current.author
        || previous.artwork != current.artwork
        || previous.permalink != current.permalink
        || previous.paused != current.paused
        || time_changed
}

fn field(value: &str) -> String {
    let value = value.trim();
    let mut length = 0;
    let mut result = String::new();
    for character in value.chars() {
        length += character.len_utf16();
        if length > 128 {
            break;
        }
        result.push(character);
    }
    if length == 1 {
        result.push('\u{200b}');
    }
    result
}

struct Connection {
    socket: Socket,
    received: Vec<u8>,
}

impl Connection {
    fn new(socket: Socket) -> Self {
        Self {
            socket,
            received: Vec::new(),
        }
    }

    // Keep partial frames when select! wakes for a playback update.
    async fn read_frame(&mut self) -> Result<(u32, Vec<u8>)> {
        let mut chunk = [0; 4096];
        loop {
            if self.received.len() >= 8 {
                let size = u32::from_le_bytes(self.received[4..8].try_into()?) as usize;
                if size > MAX_FRAME {
                    bail!("Discord IPC frame is too large");
                }
                if self.received.len() >= 8 + size {
                    let opcode = u32::from_le_bytes(self.received[..4].try_into()?);
                    let frame = self.received[8..8 + size].to_vec();
                    self.received.drain(..8 + size);
                    return Ok((opcode, frame));
                }
            }
            let size = self.socket.read(&mut chunk).await?;
            if size == 0 {
                bail!("Discord disconnected");
            }
            self.received.extend_from_slice(&chunk[..size]);
        }
    }

    async fn send_frame(&mut self, opcode: u32, data: &[u8]) -> Result<()> {
        if data.len() > MAX_FRAME {
            bail!("Discord IPC frame is too large");
        }
        let mut frame = Vec::with_capacity(8 + data.len());
        frame.extend(opcode.to_le_bytes());
        frame.extend((data.len() as u32).to_le_bytes());
        frame.extend(data);
        self.socket.write_all(&frame).await?;
        Ok(())
    }

    async fn send_json(&mut self, opcode: u32, data: Value) -> Result<()> {
        self.send_frame(opcode, &serde_json::to_vec(&data)?).await
    }

    async fn set_activity(&mut self, nonce: u64, activity: Value) -> Result<bool> {
        let nonce = nonce.to_string();
        self.send_json(
            FRAME,
            json!({
                "cmd": "SET_ACTIVITY",
                "nonce": nonce,
                "args": {"pid": std::process::id(), "activity": activity},
            }),
        )
        .await?;
        loop {
            let (opcode, data) = self.read_frame().await?;
            match opcode {
                CLOSE => bail!("Discord disconnected"),
                PING => self.send_frame(PONG, &data).await?,
                FRAME => {
                    let reply: Value = serde_json::from_slice(&data)?;
                    if reply["nonce"] == nonce {
                        return Ok(reply["evt"] != "ERROR");
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(windows)]
async fn open(path: &Path) -> io::Result<Socket> {
    ClientOptions::new().open(path)
}

#[cfg(unix)]
async fn open(path: &Path) -> io::Result<Socket> {
    Socket::connect(path).await
}

#[cfg(windows)]
fn socket_paths() -> Vec<PathBuf> {
    (0..10)
        .map(|index| PathBuf::from(format!(r"\\.\pipe\discord-ipc-{index}")))
        .collect()
}

#[cfg(unix)]
fn socket_paths() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    for directory in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .filter_map(env::var_os)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .chain(std::iter::once(env::temp_dir()))
    {
        if !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    let mut paths = Vec::new();
    for index in 0..10 {
        let name = format!("discord-ipc-{index}");
        for directory in &directories {
            paths.extend([
                directory.join(&name),
                directory.join("app/com.discordapp.Discord").join(&name),
                directory.join("snap.discord").join(&name),
            ]);
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_ignores_clock_jitter_and_updates_after_a_seek() {
        let track = Track {
            title: "Трек".into(),
            author: "Автор".into(),
            artwork_url: "https://i1.sndcdn.com/artworks-large.jpg".into(),
            permalink_url: "https://soundcloud.com/author/track".into(),
            duration: 180.0,
            ..Track::default()
        };
        let mut previous = Activity::from_track(Some(track.clone())).unwrap();
        previous.timing = Some((500, 180));
        let mut current = Activity::from_track(Some(track.clone())).unwrap();
        current.timing = Some((501, 180));
        assert!(!activity_changed(Some(&previous), Some(&current)));
        current.timing = Some((450, 180));
        assert!(activity_changed(Some(&previous), Some(&current)));

        let payload = current.payload();
        assert_eq!(payload["timestamps"], json!({"start": 450, "end": 630}));
        assert_eq!(
            payload["assets"]["large_image"],
            "https://i1.sndcdn.com/artworks-t300x300.jpg"
        );
        assert_eq!(payload["buttons"][0]["url"], track.permalink_url);

        let paused = Activity::from_track(Some(Track {
            paused: true,
            ..track
        }))
        .unwrap()
        .payload();
        assert_eq!(paused["state"], "Пауза · Автор");
        assert!(paused.get("timestamps").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_partially_read_frame_survives_a_cancelled_read() -> Result<()> {
        let (socket, mut peer) = Socket::pair()?;
        let mut connection = Connection::new(socket);
        peer.write_all(&FRAME.to_le_bytes()).await?;
        timeout(IO_TIMEOUT, connection.socket.readable()).await??;
        assert!(
            timeout(Duration::from_millis(20), connection.read_frame())
                .await
                .is_err()
        );
        assert_eq!(connection.received, FRAME.to_le_bytes());

        peer.write_all(&3_u32.to_le_bytes()).await?;
        peer.write_all(b"abc").await?;
        let frame = timeout(IO_TIMEOUT, connection.read_frame()).await??;
        assert_eq!(frame, (FRAME, b"abc".to_vec()));
        Ok(())
    }
}
