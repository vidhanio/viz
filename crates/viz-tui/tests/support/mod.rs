//! Sabadoned daemon + runtime terminal-seam harness for black-box TUI tests.

#![expect(
    dead_code,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::wildcard_enum_match_arm,
    clippy::panic,
    clippy::unused_async,
    clippy::unused_async_trait_impl,
    clippy::manual_assert,
    reason = "shared test helpers stay direct and colocated"
)]

use std::{
    collections::HashMap,
    convert::Infallible,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    backend::{Backend, ClearType, TestBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
    style::Color,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use viz_client::{
    ClientOptions, Endpoint, SocketPath, WorkspaceClient,
    protocol::{
        AttachmentInput, ErrorCode, Request, RpcError, ThreadDetail, ThreadId, WireMessage, methods,
    },
};
use viz_server::Server;
use viz_tui::TuiError;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../viz/tests/fixtures/echo_acp.py"
);
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct Frame {
    pub text: String,
    pub raw: String,
    pub bgs: Vec<Vec<Color>>,
    pub cells: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMethod {
    Subscribe,
    Unsubscribe,
    Launch,
    Stop,
    Send,
    Answer,
    Entries,
    FileBrowse,
    Snapshot,
    Other,
}

#[derive(Debug)]
pub struct ProxyEvent {
    pub method: ProxyMethod,
}

#[derive(Clone, Default)]
pub struct ProxySpec {
    pub subscribe_failures: usize,
    pub answer_failures: usize,
    pub drop_send_ack: Arc<AtomicBool>,
    pub subscribe_gate: Option<watch::Receiver<bool>>,
    pub launch_gate: Option<watch::Receiver<bool>>,
    pub stop_gate: Option<watch::Receiver<bool>>,
    pub entries_gate: Option<watch::Receiver<bool>>,
    pub first_filebrowse_gate: Option<watch::Receiver<bool>>,
    pub snapshot_gate: Option<watch::Receiver<bool>>,
    pub launch_failures: usize,
    pub launch_failure_gate: Option<watch::Receiver<bool>>,
}

pub fn gate() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}

#[expect(
    clippy::partial_pub_fields,
    reason = "test harness exposes shared fields"
)]
pub struct Proxy {
    pub endpoint: Endpoint,
    pub events: mpsc::UnboundedReceiver<ProxyEvent>,
    accept: JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl Proxy {
    pub fn start(real_socket: PathBuf, root: &Path, spec: ProxySpec) -> Self {
        let path = root.join("proxy.sock");
        let _ignored = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind proxy socket");
        let endpoint = Endpoint::Unix(SocketPath::new(path).expect("proxy socket path"));
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let accept = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let real = real_socket.clone();
                let spec = spec.clone();
                let events = event_tx.clone();
                tokio::spawn(async move {
                    let _ignored = relay(client, real, spec, events).await;
                });
            }
        });
        Self {
            endpoint,
            events: event_rx,
            accept,
        }
    }

    pub async fn wait_method(&mut self, method: ProxyMethod) -> ProxyEvent {
        timeout(PATIENCE, async {
            loop {
                let event = self.events.recv().await.expect("proxy events closed");
                if event.method == method {
                    return event;
                }
            }
        })
        .await
        .expect("timed out waiting for proxied request")
    }
}

async fn relay(
    client: UnixStream,
    real_socket: PathBuf,
    mut spec: ProxySpec,
    events: mpsc::UnboundedSender<ProxyEvent>,
) -> io::Result<()> {
    let server = UnixStream::connect(real_socket).await?;
    let (cr, cw) = client.into_split();
    let (sr, sw) = server.into_split();
    let (client_out_tx, mut client_out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (server_out_tx, mut server_out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let client_writer = tokio::spawn(async move {
        let mut cw = cw;
        while let Some(payload) = client_out_rx.recv().await {
            if write_frame(&mut cw, &payload).await.is_err() {
                break;
            }
        }
    });
    let server_writer = tokio::spawn(async move {
        let mut sw = sw;
        while let Some(payload) = server_out_rx.recv().await {
            if write_frame(&mut sw, &payload).await.is_err() {
                break;
            }
        }
    });
    let (client_rx_tx, mut client_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (server_rx_tx, mut server_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let client_reader = tokio::spawn(async move {
        let mut cr = cr;
        while let Ok(Some(frame)) = read_frame(&mut cr).await {
            if client_rx_tx.send(frame).is_err() {
                break;
            }
        }
    });
    let server_reader = tokio::spawn(async move {
        let mut sr = sr;
        while let Ok(Some(frame)) = read_frame(&mut sr).await {
            if server_rx_tx.send(frame).is_err() {
                break;
            }
        }
    });
    let mut pending: HashMap<u64, watch::Receiver<bool>> = HashMap::new();
    let mut filebrowse_held = false;
    let mut snapshot_held = false;
    let mut drop_response_id = None;
    loop {
        tokio::select! {
            client_frame = client_rx.recv() => {
                let Some(payload) = client_frame else { break };
                let Ok(WireMessage::Request { id, request }) =
                    serde_json::from_slice::<WireMessage>(&payload)
                else {
                    let _ignored = server_out_tx.send(payload);
                    continue;
                };
                let method = ProxyMethod::of(&request);
                if method != ProxyMethod::Other {
                    let _ignored = events.send(ProxyEvent { method });
                }
                match method {
                    ProxyMethod::Subscribe if spec.subscribe_failures > 0 => {
                        spec.subscribe_failures -= 1;
                        let _ignored = client_out_tx.send(error_response(id, "injected subscribe failure"));
                    }
                    ProxyMethod::Answer if spec.answer_failures > 0 => {
                        spec.answer_failures -= 1;
                        let _ignored = client_out_tx.send(error_response(id, "injected answer failure"));
                    }
                    ProxyMethod::Launch if spec.launch_failures > 0 => {
                        spec.launch_failures -= 1;
                        let failure = error_response(id, "injected launch failure");
                        if let Some(gate) = spec.launch_failure_gate.clone() {
                            let output = client_out_tx.clone();
                            tokio::spawn(async move {
                                wait_gate(gate).await;
                                let _ignored = output.send(failure);
                            });
                        } else {
                            let _ignored = client_out_tx.send(failure);
                        }
                    }
                    ProxyMethod::Send if spec.drop_send_ack.swap(false, Ordering::SeqCst) => {
                        drop_response_id = Some(id);
                        let _ignored = server_out_tx.send(payload);
                    }
                    _ => {
                        let gate = match method {
                            ProxyMethod::Subscribe => spec.subscribe_gate.clone(),
                            ProxyMethod::Launch => spec.launch_gate.clone(),
                            ProxyMethod::Stop => spec.stop_gate.clone(),
                            ProxyMethod::Entries => spec.entries_gate.clone(),
                            ProxyMethod::FileBrowse if !filebrowse_held => {
                                filebrowse_held = true;
                                spec.first_filebrowse_gate.clone()
                            }
                            ProxyMethod::Snapshot if !snapshot_held => {
                                snapshot_held = true;
                                spec.snapshot_gate.clone()
                            }
                            _ => None,
                        };
                        if let Some(gate) = gate {
                            pending.insert(id, gate);
                        }
                        let _ignored = server_out_tx.send(payload);
                    }
                }
            }
            server_frame = server_rx.recv() => {
                let Some(payload) = server_frame else { break };
                if drop_response_id.is_some_and(|dropped| {
                    serde_json::from_slice::<WireMessage>(&payload)
                        .is_ok_and(|message| {
                            matches!(message, WireMessage::Response { id, .. } if id == dropped)
                        })
                }) {
                    break;
                }
                let response_id = serde_json::from_slice::<WireMessage>(&payload)
                    .ok()
                    .and_then(|message| match message {
                        WireMessage::Response { id, .. } => Some(id),
                        _ => None,
                    });
                if let Some(gate) = response_id.and_then(|id| pending.remove(&id)) {
                    let output = client_out_tx.clone();
                    tokio::spawn(async move {
                        wait_gate(gate).await;
                        let _ignored = output.send(payload);
                    });
                } else {
                    let _ignored = client_out_tx.send(payload);
                }
            }
        }
    }
    drop(client_out_tx);
    drop(server_out_tx);
    drop(pending);
    client_writer.abort();
    server_writer.abort();
    client_reader.abort();
    server_reader.abort();
    Ok(())
}

impl ProxyMethod {
    const fn of(request: &Request) -> Self {
        match request {
            Request::ThreadSubscribe(methods::ThreadSubscribe { .. }) => Self::Subscribe,
            Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { .. }) => Self::Unsubscribe,
            Request::ThreadLaunch(methods::ThreadLaunch { .. }) => Self::Launch,
            Request::ThreadStop(methods::ThreadStop { .. }) => Self::Stop,
            Request::ThreadSend(methods::ThreadSend { .. }) => Self::Send,
            Request::QuestionAnswer(methods::QuestionAnswer { .. }) => Self::Answer,
            Request::ThreadEntries(methods::ThreadEntries { .. }) => Self::Entries,
            Request::FileBrowse(methods::FileBrowse { .. }) => Self::FileBrowse,
            Request::WorkspaceSnapshot(methods::WorkspaceSnapshot) => Self::Snapshot,
            _ => Self::Other,
        }
    }
}

async fn wait_gate(mut gate: watch::Receiver<bool>) {
    if !*gate.borrow() {
        let _ignored = gate.wait_for(|ready| *ready).await;
    }
}

fn error_response(id: u64, message: &str) -> Vec<u8> {
    serde_json::to_vec(&WireMessage::Response {
        id,
        result: Err(RpcError::new(ErrorCode::Unavailable, message)),
    })
    .expect("encode synthetic error")
}

async fn read_frame(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    match stream.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = usize::try_from(u32::from_be_bytes(header)).unwrap_or(usize::MAX);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await?;
    Ok(Some(body))
}

async fn write_frame(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    payload: &[u8],
) -> io::Result<()> {
    let length =
        u32::try_from(payload.len()).map_err(|_error| io::Error::other("frame too large"))?;
    stream.write_all(&length.to_be_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

#[expect(
    clippy::partial_pub_fields,
    reason = "test harness exposes shared fields"
)]
pub struct TestDaemon {
    dir: TempDir,
    pub config: PathBuf,
    pub socket: PathBuf,
    pub endpoint: Endpoint,
    pub work: PathBuf,
    pub client: WorkspaceClient,
    server: Option<Server>,
}

impl TestDaemon {
    /// Coverage instrumentation environment inherited by spawned harnesses;
    /// empty outside coverage runs.
    fn coverage_env() -> Vec<(String, String)> {
        std::env::vars_os()
            .filter_map(|(name, value)| {
                let name = name.into_string().ok()?;
                let value = value.into_string().ok()?;
                (name == "LLVM_PROFILE_FILE" || name.starts_with("CARGO_LLVM_COV"))
                    .then_some((name, value))
            })
            .collect()
    }

    pub async fn start(envs: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let work = root.join("work");
        fs::create_dir(&work).expect("work directory");
        for subdir in ["home", "xdg-config", "xdg-state", "xdg-runtime"] {
            fs::create_dir(root.join(subdir)).expect("sandbox directory");
        }
        let socket = root.join("run/rpc.sock");
        let state = root.join("state");
        let config = root.join("config.toml");
        let fixture = Path::new(FIXTURE).canonicalize().expect("fixture path");
        let mut args = Self::coverage_env()
            .into_iter()
            .chain(
                envs.iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
            )
            .map(|(key, value)| {
                serde_json::to_string(&format!("{key}={value}")).expect("toml string")
            })
            .collect::<Vec<_>>();
        args.push("\"python3\"".to_owned());
        args.push(dump_path(&fixture));
        let text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {}\nstate_dir = {}\n\n\
             [server.harnesses.echo]\nname = \"Echo fixture\"\ncommand = \"env\"\nargs = [{}]\n",
            dump_path(&socket),
            dump_path(&state),
            args.join(", "),
        );
        fs::write(&config, text).expect("write sandbox config");
        let server = Server::start(Some(&config)).await.expect("start daemon");
        let endpoint = Endpoint::Unix(SocketPath::new(socket.clone()).expect("socket path"));
        let client = WorkspaceClient::connect(endpoint.clone(), ClientOptions::default());
        client.wait_connected().await.expect("connect test client");
        Self {
            dir,
            config,
            socket,
            endpoint,
            work,
            client,
            server: Some(server),
        }
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn drafts(&self) -> PathBuf {
        self.root().join("state/client/drafts")
    }

    pub async fn wait_thread_count(
        &self,
        count: usize,
    ) -> Vec<viz_client::protocol::ThreadSummary> {
        timeout(PATIENCE, async {
            loop {
                let threads = self.client.snapshot().workspace.threads().to_vec();
                if threads.len() == count {
                    return threads;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {count} threads"))
    }

    pub async fn launch(&self, cwd: &Path, title: &str, prompt: Option<&str>) -> ThreadId {
        let request = methods::ThreadLaunch {
            cwd: cwd.to_string_lossy().into_owned(),
            parent: None,
            thread_id: None,
            turn_id: None,
            title: Some(title.to_owned()),
            worktree_branch: None,
            harness: None,
            settings: viz_client::protocol::ThreadSettings::default(),
            prompt: prompt.map(ToOwned::to_owned),
            attachments: Vec::<AttachmentInput>::new(),
        };
        self.client
            .call(request)
            .await
            .expect("launch thread")
            .summary
            .id
    }

    pub async fn thread(&self, id: &ThreadId) -> ThreadDetail {
        self.client
            .call(methods::ThreadGet { id: id.clone() })
            .await
            .expect("thread get")
    }

    pub async fn wait_thread<F>(&self, id: &ThreadId, label: &str, condition: F) -> ThreadDetail
    where
        F: Fn(&ThreadDetail) -> bool + Send + Sync,
    {
        timeout(PATIENCE, async {
            loop {
                let detail = self.thread(id).await;
                if condition(&detail) {
                    return detail;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
    }

    pub async fn shutdown(&mut self) {
        self.client.close();
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.client.close();
    }
}

fn dump_path(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy().into_owned()).expect("path string")
}

#[expect(
    clippy::partial_pub_fields,
    reason = "test harness exposes shared fields"
)]
pub struct TuiHarness {
    pub daemon: TestDaemon,
    pub proxy: Option<Proxy>,
    events: Option<mpsc::UnboundedSender<io::Result<Event>>>,
    frames: mpsc::UnboundedReceiver<Frame>,
    raw: mpsc::UnboundedReceiver<Vec<u8>>,
    task: Option<JoinHandle<Result<(), TuiError>>>,
    pub last: Option<Frame>,
}

impl TuiHarness {
    pub async fn new(
        daemon: TestDaemon,
        thread: Option<ThreadId>,
        prompt: Option<String>,
        width: u16,
        height: u16,
        proxy_spec: Option<ProxySpec>,
    ) -> Self {
        let proxy = proxy_spec.map(|spec| Proxy::start(daemon.socket.clone(), daemon.root(), spec));
        let endpoint = proxy
            .as_ref()
            .map_or_else(|| daemon.endpoint.clone(), |proxy| proxy.endpoint.clone());
        let (events_tx, events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let (frames_tx, frames_rx) = mpsc::unbounded_channel::<Frame>();
        let (raw_tx, raw_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let backend = CaptureBackend::new(width, height, frames_tx);
        let stream = futures_util::stream::unfold(events_rx, |mut rx| async move {
            rx.recv().await.map(|event| (event, rx))
        });
        let write_raw = move |bytes: &[u8]| -> io::Result<()> {
            let _ignored = raw_tx.send(bytes.to_vec());
            Ok(())
        };
        let suspend = || -> io::Result<()> { Ok(()) };
        let resume = || -> io::Result<()> { Ok(()) };
        let config = daemon.config.clone();
        let task = tokio::spawn(viz_tui::run_with(
            Some(config),
            endpoint,
            thread,
            prompt,
            backend,
            stream,
            write_raw,
            suspend,
            resume,
        ));
        Self {
            daemon,
            proxy,
            events: Some(events_tx),
            frames: frames_rx,
            raw: raw_rx,
            task: Some(task),
            last: None,
        }
    }

    pub fn event(&self, event: Event) {
        self.events
            .as_ref()
            .expect("events closed")
            .send(Ok(event))
            .expect("send event");
    }

    pub fn key(&self, code: KeyCode) {
        self.key_mod(code, KeyModifiers::NONE);
    }

    pub fn key_mod(&self, code: KeyCode, modifiers: KeyModifiers) {
        self.event(Event::Key(KeyEvent::new(code, modifiers)));
    }

    pub fn press(&self, code: KeyCode) {
        self.key(code);
    }

    pub fn type_text(&self, text: &str) {
        for ch in text.chars() {
            match ch {
                '\n' => self.key_mod(KeyCode::Enter, KeyModifiers::SHIFT),
                ch => self.key(KeyCode::Char(ch)),
            }
        }
    }

    pub fn paste(&self, text: &str) {
        self.event(Event::Paste(text.to_owned()));
    }

    pub fn click(&self, column: u16, row: u16) {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            self.event(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        }
    }

    pub fn drag(&self, column: u16, row: u16) {
        self.mouse(MouseEventKind::Drag(MouseButton::Left), column, row);
    }

    pub fn mouse(&self, kind: MouseEventKind, column: u16, row: u16) {
        self.event(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    pub fn position_of(&self, needle: &str) -> (u16, u16) {
        self.position_of_in("", needle)
    }

    pub fn wheel(&self, column: u16, row: u16, up: bool) {
        let kind = if up {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        };
        self.event(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    pub fn focus_composer(&self) {
        self.key(KeyCode::Esc);
    }

    pub fn quit_key(&self) {
        self.key_mod(KeyCode::Char('q'), KeyModifiers::CONTROL);
    }

    pub async fn next_frame(&mut self) -> Frame {
        let frame = timeout(PATIENCE, self.frames.recv())
            .await
            .expect("frame timeout")
            .expect("frames closed");
        self.last = Some(frame.clone());
        frame
    }

    pub async fn wait_frame<F>(&mut self, mut predicate: F) -> Frame
    where
        F: FnMut(&Frame) -> bool,
    {
        if let Some(frame) = self.last.as_ref()
            && predicate(frame)
        {
            return frame.clone();
        }
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out waiting for frame; last frame:\n{}",
                    self.last
                        .as_ref()
                        .map_or("<none>", |frame| frame.raw.as_str())
                );
            }
            let frame = timeout(remaining, self.frames.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for frame; last frame:\n{}",
                        self.last
                            .as_ref()
                            .map_or("<none>", |frame| frame.raw.as_str())
                    )
                })
                .expect("frames closed");
            self.last = Some(frame.clone());
            if predicate(&frame) {
                return frame;
            }
        }
    }

    pub async fn wait_text(&mut self, needle: &str) -> Frame {
        self.wait_frame(|frame| frame.text.contains(needle) || frame.raw.contains(needle))
            .await
    }

    pub async fn wait_quiet(&mut self) {
        if let Ok(Some(frame)) = timeout(Duration::from_millis(120), self.frames.recv()).await {
            self.last = Some(frame);
        }
        while let Ok(frame) = self.frames.try_recv() {
            self.last = Some(frame);
        }
    }

    pub fn snapshot(&self) -> String {
        self.last
            .as_ref()
            .expect("a frame has been rendered")
            .text
            .clone()
    }

    pub fn position_of_in(&self, line_needle: &str, needle: &str) -> (u16, u16) {
        let frame = self.last.as_ref().expect("frame");
        for (row, cells) in frame.cells.iter().enumerate() {
            let mut display = String::new();
            let mut byte_columns = Vec::new();
            let mut x = 0usize;
            while x < cells.len() {
                let symbol = &cells[x];
                let width = unicode_width::UnicodeWidthStr::width(symbol.as_str()).max(1);
                display.push_str(symbol);
                byte_columns.extend(std::iter::repeat_n(x, symbol.len()));
                x += width;
            }
            if !display.contains(line_needle) {
                continue;
            }
            if let Some(byte) = display.find(needle) {
                let column = byte_columns.get(byte).copied().unwrap_or(0);
                return (
                    u16::try_from(column).unwrap_or(u16::MAX),
                    u16::try_from(row).unwrap_or(u16::MAX),
                );
            }
        }
        panic!(
            "text {needle:?} not in line containing {line_needle:?}:\n{}",
            frame.raw
        );
    }

    pub async fn wait_raw_contains(&mut self, needle: &[u8]) -> Vec<u8> {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        let mut collected = Vec::new();
        loop {
            while let Ok(chunk) = self.raw.try_recv() {
                collected.extend(chunk);
                if collected
                    .windows(needle.len())
                    .any(|window| window == needle)
                {
                    return collected;
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for raw output {needle:?}"
            );
            let chunk = timeout(remaining, self.raw.recv())
                .await
                .expect("raw output timeout")
                .expect("raw output closed");
            collected.extend(chunk);
            if collected
                .windows(needle.len())
                .any(|window| window == needle)
            {
                return collected;
            }
        }
    }

    pub async fn wait_proxy(&mut self, method: ProxyMethod) -> ProxyEvent {
        self.proxy
            .as_mut()
            .expect("proxy enabled")
            .wait_method(method)
            .await
    }

    pub fn click_row(&self, needle: &str) {
        let frame = self.last.as_ref().expect("frame");
        let (row, column) = frame
            .raw
            .lines()
            .enumerate()
            .find_map(|(row, line)| {
                line.find(needle).map(|byte| {
                    let column = line[..byte].chars().count();
                    (row, column)
                })
            })
            .unwrap_or_else(|| panic!("text {needle:?} not in frame:\n{}", frame.raw));
        self.click(
            u16::try_from(column + 1).unwrap_or(u16::MAX),
            u16::try_from(row).unwrap_or(u16::MAX),
        );
    }

    pub fn click_sidebar_row(&self, needle: &str) {
        let frame = self.last.as_ref().expect("frame");
        let row = frame
            .raw
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("sidebar text {needle:?} not in frame"));
        self.click(4, u16::try_from(row).unwrap_or(u16::MAX));
    }

    pub async fn finish(mut self) -> Result<(), TuiError> {
        drop(self.events.take());
        let task = self.task.take().expect("runtime task");
        let result = timeout(PATIENCE, task)
            .await
            .expect("runtime exit timeout")
            .expect("runtime join");
        drop(self.proxy.take());
        self.daemon.shutdown().await;
        result
    }

    pub async fn shutdown_ok(self) {
        self.finish().await.expect("runtime exit");
    }
}

impl Drop for TuiHarness {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct CaptureBackend {
    inner: TestBackend,
    frames: mpsc::UnboundedSender<Frame>,
}

impl CaptureBackend {
    fn new(width: u16, height: u16, frames: mpsc::UnboundedSender<Frame>) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            frames,
        }
    }
}

const fn infallible(never: Infallible) -> io::Error {
    match never {}
}

impl Backend for CaptureBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content).map_err(infallible)?;
        let buffer = self.inner.buffer();
        let raw = frame_text(buffer);
        let bgs = (buffer.area.y..buffer.area.bottom())
            .map(|y| {
                (buffer.area.x..buffer.area.right())
                    .map(|x| buffer[(x, y)].bg)
                    .collect()
            })
            .collect();
        let cells = (buffer.area.y..buffer.area.bottom())
            .map(|y| {
                (buffer.area.x..buffer.area.right())
                    .map(|x| strip_osc(buffer[(x, y)].symbol()))
                    .collect()
            })
            .collect();
        let _ignored = self.frames.send(Frame {
            text: normalize_ids(&raw),
            raw,
            bgs,
            cells,
        });
        Ok(())
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n).map_err(infallible)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor().map_err(infallible)
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor().map_err(infallible)
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position().map_err(infallible)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position).map_err(infallible)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear().map_err(infallible)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type).map_err(infallible)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size().map_err(infallible)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size().map_err(infallible)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush().map_err(infallible)
    }
}

fn frame_text(buffer: &ratatui::buffer::Buffer) -> String {
    let area = buffer.area;
    (area.y..area.bottom())
        .map(|y| {
            let mut line = String::new();
            for x in area.x..area.right() {
                line.push_str(&strip_osc(buffer[(x, y)].symbol()));
            }
            line.trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_osc(symbol: &str) -> String {
    let mut out = String::new();
    let mut rest = symbol;
    while let Some(start) = rest.find('\x1b') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let Some(end) = after.find("\x1b\\") else {
            break;
        };
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn normalize_ids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find("thr_") {
        out.push_str(&rest[..position + 4]);
        rest = &rest[position + 4..];
        let end = rest
            .char_indices()
            .take_while(|(_, ch)| ch.is_ascii_hexdigit() || *ch == '-')
            .map(|(index, ch)| index + ch.len_utf8())
            .last()
            .unwrap_or(0);
        if end > 0 {
            out.push_str("<id>");
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}
