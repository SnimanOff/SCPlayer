use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::process::{Child, Command};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};

const STARTUP_LIMIT: Duration = Duration::from_secs(6);
const LOAD_LIMIT: Duration = Duration::from_secs(25);
const IDLE_LIMIT: Duration = Duration::from_secs(8);
const WRITE_LIMIT: Duration = Duration::from_secs(2);
const POSITION_INTERVAL: Duration = Duration::from_millis(150);
const MAX_FRAME: u64 = 64 * 1024;

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Snapshot {
    pub generation: u64,
    pub loaded: bool,
    pub paused: bool,
    pub buffering: bool,
    pub position: f64,
    pub duration: f64,
}

#[derive(Debug)]
pub struct Event {
    pub generation: u64,
    pub kind: EventKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EventKind {
    Ended,
    Error(String),
}

pub struct Mpv {
    commands: mpsc::UnboundedSender<Action>,
    volume: watch::Sender<f64>,
    events: mpsc::UnboundedReceiver<Event>,
    state: Arc<Mutex<Snapshot>>,
    worker: JoinHandle<()>,
}

impl Mpv {
    pub fn spawn(
        runtime: &Handle,
        configured_path: Option<PathBuf>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (commands, requests) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::unbounded_channel();
        let (volume, volumes) = watch::channel(80.0);
        let state = Arc::new(Mutex::new(Snapshot::default()));
        let worker = runtime.spawn(run(
            configured_path,
            requests,
            volumes,
            Publisher {
                events: events_tx,
                state: state.clone(),
                wake,
            },
        ));
        Self {
            commands,
            volume,
            events,
            state,
            worker,
        }
    }

    pub fn load(&self, generation: u64, url: String, volume: f64) {
        self.volume(volume);
        let _ = self.commands.send(Action::Load { generation, url });
    }

    pub fn pause(&self, paused: bool) {
        let _ = self.commands.send(Action::Pause(paused));
    }

    pub fn seek(&self, seconds: f64) {
        if seconds.is_finite() {
            let _ = self.commands.send(Action::Seek(seconds.max(0.0)));
        }
    }

    pub fn volume(&self, volume: f64) {
        if volume.is_finite() {
            let volume = volume.clamp(0.0, 100.0);
            self.volume.send_if_modified(|current| {
                let changed = *current != volume;
                *current = volume;
                changed
            });
        }
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Action::Stop);
    }

    pub fn snapshot(&self) -> Snapshot {
        *self.state.lock().expect("mpv state lock")
    }

    pub fn try_event(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

enum Action {
    Load { generation: u64, url: String },
    Pause(bool),
    Seek(f64),
    Stop,
}

struct Publisher<F> {
    events: mpsc::UnboundedSender<Event>,
    state: Arc<Mutex<Snapshot>>,
    wake: F,
}

impl<F: Fn()> Publisher<F> {
    fn snapshot(&self, snapshot: Snapshot, wake: bool) {
        *self.state.lock().expect("mpv state lock") = snapshot;
        if wake {
            (self.wake)();
        }
    }

    fn event(&self, generation: u64, kind: EventKind) {
        let _ = self.events.send(Event { generation, kind });
        (self.wake)();
    }
}

async fn run(
    path: Option<PathBuf>,
    mut commands: mpsc::UnboundedReceiver<Action>,
    mut volumes: watch::Receiver<f64>,
    publisher: Publisher<impl Fn()>,
) {
    while let Some(action) = commands.recv().await {
        let Action::Load {
            mut generation,
            mut url,
        } = action
        else {
            continue;
        };
        let mut playback = Playback::default();
        let initial_volume = *volumes.borrow_and_update();
        let session = Session::start(path.as_deref(), initial_volume).await;

        // A switch or stop can arrive while mpv is starting. Start only the latest track.
        let mut stopped = false;
        while let Ok(command) = commands.try_recv() {
            match command {
                Action::Load {
                    generation: next,
                    url: next_url,
                } => {
                    generation = next;
                    url = next_url;
                    stopped = false;
                }
                Action::Stop => stopped = true,
                _ => {}
            }
        }

        let mut session = match session {
            Ok(session) => session,
            Err(error) => {
                if !stopped {
                    publisher.event(generation, EventKind::Error(error.to_string()));
                }
                continue;
            }
        };
        let first = if stopped {
            Action::Stop
        } else {
            Action::Load { generation, url }
        };
        if let Err(error) = session
            .run(
                first,
                &mut playback,
                &mut commands,
                &mut volumes,
                &publisher,
            )
            .await
            && let Some(generation) = playback.generation
        {
            publisher.snapshot(
                Snapshot {
                    generation,
                    ..Snapshot::default()
                },
                false,
            );
            publisher.event(generation, EventKind::Error(error.to_string()));
        }
    }
}

#[cfg(unix)]
type Socket = tokio::net::UnixStream;
#[cfg(windows)]
type Socket = tokio::net::windows::named_pipe::NamedPipeClient;

struct Session {
    child: Child,
    input: BufReader<ReadHalf<Socket>>,
    output: WriteHalf<Socket>,
    next_request: u64,
    _directory: tempfile::TempDir,
    #[cfg(windows)]
    _job: std::os::windows::io::OwnedHandle,
}

impl Session {
    async fn start(configured_path: Option<&Path>, volume: f64) -> Result<Self> {
        let directory = tempfile::Builder::new().prefix("scp-").tempdir()?;
        #[cfg(unix)]
        let endpoint = directory.path().join("mpv.sock");
        #[cfg(windows)]
        let endpoint = Path::new(r"\\.\pipe\").join(directory.path().file_name().unwrap());

        let mut command = Command::new(mpv_executable(configured_path));
        let mut ipc_arg = std::ffi::OsString::from("--input-ipc-server=");
        ipc_arg.push(&endpoint);
        command
            .args([
                "--idle=yes",
                "--no-video",
                "--no-terminal",
                "--no-config",
                "--load-scripts=no",
                "--ytdl=no",
                "--cache=yes",
                "--demuxer-max-bytes=4MiB",
                "--demuxer-max-back-bytes=2MiB",
                "--demuxer-donate-buffer=no",
                "--cache-secs=30",
                "--network-timeout=15",
            ])
            .arg(format!("--volume={volume}"))
            .arg(ipc_arg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(test)]
        command.arg("--ao=null");
        prepare_child(&mut command);
        let mut child = command
            .spawn()
            .context("Не удалось запустить mpv. Проверьте установку или MPV_PATH")?;
        #[cfg(windows)]
        let job = bind_child(&child).context("Не удалось привязать процесс mpv к плееру")?;

        let socket = timeout(STARTUP_LIMIT, async {
            loop {
                if child.try_wait()?.is_some() {
                    bail!("mpv завершился при запуске");
                }
                if let Ok(socket) = connect(&endpoint).await {
                    return Ok(socket);
                }
                sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .context("mpv не открыл IPC при запуске")??;

        let (input, output) = tokio::io::split(socket);
        let mut session = Self {
            child,
            input: BufReader::new(input),
            output,
            next_request: 1,
            _directory: directory,
            #[cfg(windows)]
            _job: job,
        };
        for (index, name) in ["time-pos", "duration", "pause", "paused-for-cache"]
            .iter()
            .enumerate()
        {
            session
                .write(&[json!({"command": ["observe_property", index + 1, name]})])
                .await?;
        }
        Ok(session)
    }

    async fn run(
        &mut self,
        first: Action,
        playback: &mut Playback,
        commands: &mut mpsc::UnboundedReceiver<Action>,
        volumes: &mut watch::Receiver<f64>,
        publisher: &Publisher<impl Fn()>,
    ) -> Result<()> {
        let volume = *volumes.borrow_and_update();
        self.action(first, playback, volume).await?;
        publisher.snapshot(playback.snapshot, true);
        let mut frame = Vec::with_capacity(4096);
        let mut last_position_wake = Instant::now();
        loop {
            let remaining = MAX_FRAME - frame.len() as u64;
            let mut reader = (&mut self.input).take(remaining);
            let deadline = playback.deadline.unwrap_or_else(Instant::now);
            let idle_deadline = playback.idle_since.unwrap_or_else(Instant::now) + IDLE_LIMIT;
            tokio::select! {
                read = reader.read_until(b'\n', &mut frame) => {
                    if read? == 0 || !frame.ends_with(b"\n") {
                        bail!("Соединение с mpv закрыто или ответ превышает допустимый размер");
                    }
                    if let Ok(message) = serde_json::from_slice::<Message<'_>>(&frame) {
                        let before = playback.snapshot;
                        let event = playback.message(&message);
                        let after = playback.snapshot;
                        if before != after {
                            let immediate = before.loaded != after.loaded
                                || before.paused != after.paused
                                || before.buffering != after.buffering
                                || before.duration != after.duration
                                || after.paused
                                || (before.position - after.position).abs() > 0.75;
                            let wake = immediate || last_position_wake.elapsed() >= POSITION_INTERVAL;
                            if wake {
                                last_position_wake = Instant::now();
                            }
                            publisher.snapshot(after, wake);
                        }
                        if let Some(event) = event {
                            publisher.event(after.generation, event);
                        }
                    }
                    frame.clear();
                }
                request = commands.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    let before = playback.snapshot;
                    let volume = *volumes.borrow();
                    self.action(request, playback, volume).await?;
                    if before != playback.snapshot {
                        publisher.snapshot(playback.snapshot, true);
                    }
                }
                changed = volumes.changed() => {
                    if changed.is_err() { return Ok(()) }
                    let volume = *volumes.borrow_and_update();
                    self.write(&[json!({"command": ["set_property", "volume", volume]})]).await?;
                }
                _ = self.child.wait() => bail!("Аудиодвижок mpv завершил работу"),
                _ = sleep_until(deadline), if playback.deadline.is_some() => bail!("mpv не смог загрузить поток вовремя"),
                _ = sleep_until(idle_deadline), if playback.idle_since.is_some() => {
                    self.child.kill().await.context("Не удалось завершить неактивный mpv")?;
                    return Ok(());
                }
            }
        }
    }

    async fn action(&mut self, action: Action, playback: &mut Playback, volume: f64) -> Result<()> {
        match action {
            Action::Load { generation, url } => {
                let load = self.next_request;
                let playlist = load + 1;
                self.next_request += 2;
                playback.load(generation, load, playlist);
                self.write(&[
                    json!({"command": ["set_property", "volume", volume]}),
                    json!({"command": ["loadfile", url, "replace"], "request_id": load}),
                    json!({"command": ["set_property", "pause", false]}),
                    json!({"command": ["get_property", "playlist/0/id"], "request_id": playlist}),
                ])
                .await
            }
            Action::Stop => {
                playback.stop();
                self.write(&[json!({"command": ["stop"]})]).await
            }
            Action::Pause(paused) if playback.generation.is_some() => {
                self.write(&[json!({"command": ["set_property", "pause", paused]})])
                    .await
            }
            Action::Seek(seconds) if playback.snapshot.loaded => {
                self.write(&[json!({"command": ["seek", seconds, "absolute+exact"]})])
                    .await
            }
            _ => Ok(()),
        }
    }

    async fn write(&mut self, commands: &[Value]) -> Result<()> {
        let mut bytes = Vec::new();
        for command in commands {
            serde_json::to_writer(&mut bytes, command)?;
            bytes.push(b'\n');
        }
        timeout(WRITE_LIMIT, self.output.write_all(&bytes))
            .await
            .context("mpv не ответил на команду")?
            .context("Потеряно соединение с mpv")
    }
}

#[derive(Default)]
struct Playback {
    generation: Option<u64>,
    snapshot: Snapshot,
    expected: Option<Expected>,
    observed: Snapshot,
    observed_id: Option<i64>,
    desired_id: Option<i64>,
    deadline: Option<Instant>,
    idle_since: Option<Instant>,
}

struct Expected {
    load: u64,
    playlist: u64,
    early_end: Option<(i64, EventKind)>,
}

#[derive(Deserialize)]
struct Message<'a> {
    request_id: Option<u64>,
    #[serde(default)]
    event: &'a str,
    #[serde(default)]
    error: &'a str,
    #[serde(default)]
    name: &'a str,
    #[serde(default)]
    reason: &'a str,
    #[serde(default)]
    data: Value,
    playlist_entry_id: Option<i64>,
    playlist_insert_id: Option<i64>,
}

impl Playback {
    fn load(&mut self, generation: u64, load: u64, playlist: u64) {
        self.generation = Some(generation);
        self.idle_since = None;
        self.snapshot = Snapshot {
            generation,
            ..Snapshot::default()
        };
        self.expected = Some(Expected {
            load,
            playlist,
            early_end: None,
        });
        self.desired_id = None;
        self.deadline = Some(Instant::now() + LOAD_LIMIT);
    }

    fn stop(&mut self) {
        self.generation = None;
        self.idle_since.get_or_insert_with(Instant::now);
        self.snapshot = Snapshot {
            generation: self.snapshot.generation,
            ..Snapshot::default()
        };
        self.expected = None;
        self.desired_id = None;
        self.deadline = None;
    }

    fn message(&mut self, message: &Message<'_>) -> Option<EventKind> {
        if let Some(request) = message.request_id {
            return self.reply(request, message);
        }
        match message.event {
            "start-file" => {
                self.observed_id = message.playlist_entry_id;
                self.observed = Snapshot {
                    paused: self.observed.paused,
                    ..Snapshot::default()
                };
            }
            "file-loaded" if self.observed_id.is_some() => self.observed.loaded = true,
            "end-file" => return self.end(message),
            "property-change" => self.property(message),
            _ => {}
        }
        self.publish_observed();
        None
    }

    fn reply(&mut self, request: u64, message: &Message<'_>) -> Option<EventKind> {
        let expected = self.expected.as_ref()?;
        if request == expected.load {
            if message.error != "success" {
                self.stop();
                return Some(load_error());
            }
            if let Some(id) = message.data["playlist_entry_id"].as_i64() {
                return self.confirm_entry(id);
            }
        }
        if request != expected.playlist {
            return None;
        }
        let Some(id) = message.data.as_i64() else {
            self.stop();
            return Some(load_error());
        };
        self.confirm_entry(id)
    }

    fn confirm_entry(&mut self, id: i64) -> Option<EventKind> {
        let expected = self.expected.take()?;
        if let Some((ended_id, event)) = expected.early_end
            && ended_id == id
        {
            self.stop();
            return Some(event);
        }
        self.desired_id = Some(id);
        self.publish_observed();
        None
    }

    fn end(&mut self, message: &Message<'_>) -> Option<EventKind> {
        let id = message.playlist_entry_id?;
        if self.observed_id == Some(id) {
            self.observed_id = None;
        }
        if message.reason == "redirect" {
            if self.desired_id == Some(id) {
                self.desired_id = message.playlist_insert_id;
            }
            return None;
        }
        let event = match message.reason {
            "eof" => EventKind::Ended,
            "error" => load_error(),
            _ => return None,
        };
        if let Some(expected) = &mut self.expected {
            expected.early_end = Some((id, event));
            return None;
        }
        if self.desired_id == Some(id) {
            self.stop();
            return Some(event);
        }
        None
    }

    fn property(&mut self, message: &Message<'_>) {
        let data = &message.data;
        match message.name {
            "pause" => self.observed.paused = data.as_bool().unwrap_or(false),
            "paused-for-cache" => self.observed.buffering = data.as_bool().unwrap_or(false),
            "time-pos" => self.observed.position = data.as_f64().unwrap_or(0.0),
            "duration" => self.observed.duration = data.as_f64().unwrap_or(0.0),
            _ => {}
        }
    }

    fn publish_observed(&mut self) {
        if self.desired_id.is_some() && self.desired_id == self.observed_id {
            self.snapshot = Snapshot {
                generation: self.snapshot.generation,
                ..self.observed
            };
            if self.snapshot.loaded {
                self.deadline = None;
            }
        }
    }
}

fn load_error() -> EventKind {
    EventKind::Error("Не удалось воспроизвести поток. Попробуйте открыть трек ещё раз".into())
}

fn mpv_executable(configured: Option<&Path>) -> PathBuf {
    if let Some(configured) = configured.filter(|path| !path.as_os_str().is_empty()) {
        return configured.to_owned();
    }
    let exe = if cfg!(windows) { "mpv.exe" } else { "mpv" };
    if let Ok(current) = std::env::current_exe()
        && let Some(parent) = current.parent()
    {
        for candidate in [parent.join(exe), parent.join("bin").join(exe)] {
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(exe)
}

#[cfg(unix)]
async fn connect(endpoint: &Path) -> io::Result<Socket> {
    Socket::connect(endpoint).await
}

#[cfg(windows)]
async fn connect(endpoint: &Path) -> io::Result<Socket> {
    tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)
}

#[cfg(target_os = "linux")]
fn prepare_child(command: &mut Command) {
    let parent = std::process::id();
    // SAFETY: this pre-exec closure only calls async-signal-safe syscalls.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn prepare_child(_: &mut Command) {}

#[cfg(windows)]
fn prepare_child(command: &mut Command) {
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

#[cfg(windows)]
fn bind_child(child: &Child) -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    let process = child
        .raw_handle()
        .ok_or_else(|| anyhow::anyhow!("mpv завершился при запуске"))?;
    // SAFETY: the unnamed job is owned exactly once, and the handle and limits
    // remain valid for the duration of the Win32 calls.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let job = OwnedHandle::from_raw_handle(job);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emit(playback: &mut Playback, value: &Value) -> Option<EventKind> {
        let frame = value.to_string();
        playback.message(&serde_json::from_str(&frame).unwrap())
    }

    fn select(playback: &mut Playback, generation: u64, request: u64, id: i64) {
        playback.load(generation, request, request + 1);
        emit(
            playback,
            &json!({"request_id": request, "error": "success"}),
        );
        emit(
            playback,
            &json!({"request_id": request + 1, "error": "success", "data": id}),
        );
    }

    #[tokio::test]
    async fn stale_eof_is_ignored_when_replacing_a_track() {
        let mut playback = Playback::default();
        select(&mut playback, 1, 1, 11);
        emit(
            &mut playback,
            &json!({"event": "start-file", "playlist_entry_id": 11}),
        );
        emit(&mut playback, &json!({"event": "file-loaded"}));
        assert!(playback.snapshot.loaded);

        playback.load(2, 3, 4);
        let stale_end = json!({"event": "end-file", "playlist_entry_id": 11, "reason": "eof"});
        assert_eq!(emit(&mut playback, &stale_end), None);
        emit(
            &mut playback,
            &json!({"event": "start-file", "playlist_entry_id": 12}),
        );
        emit(&mut playback, &json!({"event": "file-loaded"}));
        assert!(!playback.snapshot.loaded);
        assert_eq!(
            emit(
                &mut playback,
                &json!({"request_id": 4, "error": "success", "data": 12})
            ),
            None
        );
        assert_eq!(playback.snapshot.generation, 2);
        assert!(playback.snapshot.loaded);
        assert!(playback.idle_since.is_none());
        assert_eq!(emit(&mut playback, &stale_end), None);
        assert_eq!(
            emit(
                &mut playback,
                &json!({"event": "end-file", "playlist_entry_id": 12, "reason": "eof"})
            ),
            Some(EventKind::Ended)
        );
        assert!(!playback.snapshot.loaded);
        assert!(playback.idle_since.is_some());
    }

    #[tokio::test]
    async fn a_track_ending_before_confirmation_advances_once() {
        let mut playback = Playback::default();
        playback.load(1, 1, 2);
        let eof = json!({"event": "end-file", "playlist_entry_id": 11, "reason": "eof"});
        assert_eq!(emit(&mut playback, &eof), None);
        assert_eq!(
            emit(&mut playback, &json!({"request_id":2, "data":11})),
            Some(EventKind::Ended)
        );
        assert_eq!(emit(&mut playback, &eof), None);
    }

    #[tokio::test]
    async fn plays_and_replaces_audio_with_real_mpv() {
        let Some(binary) = std::env::var_os("SC_PLAYER_MPV_TEST_BINARY") else {
            eprintln!("Set SC_PLAYER_MPV_TEST_BINARY to exercise real mpv IPC");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut mpv = Mpv::spawn(&Handle::current(), Some(binary.into()), || {});
        let path = test_audio(dir.path());
        mpv.load(1, path.clone(), 0.0);
        let loaded = wait_state(&mut mpv, |state| {
            state.generation == 1 && state.loaded && state.duration > 0.0
        })
        .await;
        assert!((loaded.duration - 3.0).abs() < 0.1);
        mpv.pause(true);
        wait_state(&mut mpv, |state| state.paused).await;
        mpv.seek(1.0);
        wait_state(&mut mpv, |state| (state.position - 1.0).abs() < 0.1).await;
        mpv.load(2, path, 0.0);
        wait_state(&mut mpv, |state| {
            state.generation == 2 && state.loaded && !state.paused
        })
        .await;

        let event = timeout(Duration::from_secs(8), mpv.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.generation, 2);
        assert_eq!(event.kind, EventKind::Ended);
    }

    #[tokio::test]
    async fn retires_idle_process_and_restarts_playback() {
        let Some(binary) = std::env::var_os("SC_PLAYER_MPV_TEST_BINARY").map(PathBuf::from) else {
            eprintln!("Set SC_PLAYER_MPV_TEST_BINARY to exercise real mpv IPC");
            return;
        };
        let mut session = Session::start(Some(&binary), 0.0).await.unwrap();
        let mut playback = Playback {
            idle_since: Some(Instant::now() - IDLE_LIMIT),
            ..Playback::default()
        };
        let (_command, mut commands) = mpsc::unbounded_channel();
        let (_volume, mut volumes) = watch::channel(0.0);
        let (events, mut received) = mpsc::unbounded_channel();
        let publisher = Publisher {
            events,
            state: Arc::new(Mutex::new(Snapshot::default())),
            wake: || {},
        };

        timeout(
            Duration::from_secs(3),
            session.run(
                Action::Stop,
                &mut playback,
                &mut commands,
                &mut volumes,
                &publisher,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(session.child.try_wait().unwrap().is_some());
        assert!(received.try_recv().is_err());

        let dir = tempfile::tempdir().unwrap();
        let mut mpv = Mpv::spawn(&Handle::current(), Some(binary), || {});
        mpv.load(1, test_audio(dir.path()), 0.0);
        wait_state(&mut mpv, |state| state.loaded).await;
    }

    fn test_audio(directory: &Path) -> String {
        let audio_path = directory.join("tone.wav");
        let bytes = 48_000u32;
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(bytes + 36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend_from_slice(&8_000u32.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(b"\x02\0\x10\0data");
        wav.extend_from_slice(&bytes.to_le_bytes());
        wav.resize(wav.len() + bytes as usize, 0);
        std::fs::write(&audio_path, wav).unwrap();
        audio_path.to_string_lossy().into_owned()
    }

    async fn wait_state(mpv: &mut Mpv, predicate: impl Fn(Snapshot) -> bool) -> Snapshot {
        timeout(Duration::from_secs(8), async {
            loop {
                if let Some(event) = mpv.try_event() {
                    panic!("unexpected event from mpv: {event:?}");
                }
                let state = mpv.snapshot();
                if predicate(state) {
                    return state;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("mpv state change")
    }
}
