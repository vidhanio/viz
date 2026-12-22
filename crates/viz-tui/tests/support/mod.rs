//! Real-daemon and runtime-seam harness for black-box TUI tests.
#![expect(
    dead_code,
    clippy::partial_pub_fields,
    clippy::too_many_arguments,
    clippy::wildcard_enum_match_arm,
    clippy::panic,
    reason = "shared test helpers stay direct and colocated"
)]

use std::{
    convert::Infallible,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    backend::{Backend, ClearType, TestBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{sleep, timeout},
};
use viz_app::{
    DraftTarget, Drafts, EnvId, ThreadKey,
    protocol::{
        AttachmentInput, EntryCursor, EntryData, ThreadDetail, ThreadId, ThreadSettings, Timer,
        TimerId, methods,
    },
};
use viz_client::{ClientOptions, Endpoint, SocketPath, WorkspaceClient};
use viz_config::StateRoot;
use viz_server::Server;
use viz_testkit::{ConfigBuilder, SandboxDir, mock_acp_harness};

pub const PATIENCE: Duration = Duration::from_secs(20);

pub struct TestDaemon {
    pub dir: SandboxDir,
    pub config: PathBuf,
    pub socket: PathBuf,
    pub work: PathBuf,
    client: WorkspaceClient,
    server: Option<Server>,
}

impl TestDaemon {
    pub async fn start(environment: &str) -> Self {
        Self::start_with_extra(environment, "").await
    }

    pub async fn start_with_extra(environment: &str, extra_toml: &str) -> Self {
        Self::start_configured(environment, extra_toml, false).await
    }

    pub async fn start_with_codex(environment: &str) -> Self {
        Self::start_configured(environment, "", true).await
    }

    pub async fn start_with_echo_env(environment: &str, env: &[(&str, &Path)]) -> Self {
        let mut extra = String::from("[server.harnesses.echo.env]\n");
        for (name, path) in env {
            let path =
                serde_json::to_string(path.to_str().expect("harness env path")).expect("path");
            let _written = writeln!(extra, "{name} = {{ file = {path} }}");
        }
        Self::start_configured(environment, &extra, false).await
    }

    async fn start_configured(environment: &str, extra_toml: &str, with_codex: bool) -> Self {
        let dir = SandboxDir::ephemeral().expect("sandbox");
        let work = dir.work_dir();
        fs::create_dir_all(&work).expect("work dir");
        let config = dir.config_path();
        let mut builder = ConfigBuilder::new(environment, &dir)
            .harness(mock_acp_harness("echo", "Echo", &[]))
            .default_harness("echo")
            .probe_settle_ms(20);
        if with_codex {
            builder = builder.harness(mock_acp_harness("codex", "Codex", &[]));
        }
        builder
            .extra_toml(extra_toml)
            .build()
            .write(&config)
            .expect("write server config");
        let socket = dir.default_socket().expect("default socket");
        let server = Server::start(Some(&config)).await.expect("start daemon");
        let endpoint = Endpoint::Unix(SocketPath::new(socket.clone()).expect("socket path"));
        let client = WorkspaceClient::connect(
            endpoint,
            ClientOptions {
                reconnect: viz_client::ExponentialBuilder::new()
                    .with_min_delay(Duration::from_millis(20))
                    .with_max_delay(Duration::from_millis(100))
                    .without_max_times(),
                ..ClientOptions::default()
            },
        );
        client
            .wait_connected()
            .await
            .expect("connect control client");
        Self {
            dir,
            config,
            socket,
            work,
            client,
            server: Some(server),
        }
    }

    pub async fn launch(&self, cwd: &Path, title: &str, prompt: Option<&str>) -> ThreadId {
        self.launch_with_attachments(cwd, title, prompt, Vec::new())
            .await
    }

    pub async fn launch_with_attachments(
        &self,
        cwd: &Path,
        title: &str,
        prompt: Option<&str>,
        attachments: Vec<AttachmentInput>,
    ) -> ThreadId {
        let request = methods::ThreadLaunch {
            cwd: cwd.to_string_lossy().into_owned(),
            parent: None,
            thread_id: None,
            turn_id: None,
            title: Some(title.to_owned()),
            worktree_branch: None,
            harness: Some("echo".into()),
            settings: ThreadSettings::default(),
            prompt: prompt.map(ToOwned::to_owned),
            attachments,
        };
        self.client
            .call(request)
            .await
            .expect("launch thread")
            .summary
            .id
    }

    pub async fn bot_home(&self, handle: &str) -> ThreadId {
        let snapshot = self
            .client
            .call(methods::WorkspaceSnapshot)
            .await
            .expect("workspace snapshot");
        snapshot
            .bots
            .into_iter()
            .find(|bot| bot.handle == handle)
            .expect("configured bot")
            .home_thread
    }

    pub async fn remind(&self, bot: &str, due_at: i64, prompt: &str) -> Timer {
        self.client
            .call(methods::BotRemind {
                bot: bot.to_owned(),
                due_at,
                recurrence: None,
                prompt: prompt.to_owned(),
                reply_to: None,
            })
            .await
            .expect("create timer")
    }

    pub async fn cancel_reminder(&self, id: TimerId) {
        self.client
            .call(methods::BotCancelReminder { id })
            .await
            .expect("cancel timer");
    }

    pub async fn send_with_attachments(
        &self,
        id: &ThreadId,
        text: &str,
        attachments: Vec<AttachmentInput>,
    ) {
        let _outcome = self
            .client
            .call(methods::ThreadSend {
                id: id.clone(),
                text: text.to_owned(),
                attachments,
                turn_id: None,
            })
            .await
            .expect("send prompt");
    }

    pub async fn thread(&self, id: &ThreadId) -> ThreadDetail {
        self.client
            .call(methods::ThreadGet { id: id.clone() })
            .await
            .expect("thread get")
    }

    pub async fn update_settings(&self, id: &ThreadId, settings: ThreadSettings) -> ThreadDetail {
        self.client
            .call(methods::ThreadUpdate {
                id: id.clone(),
                title: None,
                archived: None,
                unread: None,
                harness: viz_app::protocol::Patch::Unchanged,
                settings: Some(settings),
            })
            .await
            .expect("thread update")
    }

    pub async fn harnesses(&self) -> Vec<viz_app::protocol::HarnessInfo> {
        self.client
            .call(methods::WorkspaceSnapshot)
            .await
            .expect("workspace snapshot")
            .harnesses
    }

    pub async fn refresh_harnesses(&self) -> Vec<viz_app::protocol::HarnessInfo> {
        self.client
            .call(methods::HarnessesRefresh)
            .await
            .expect("refresh harnesses")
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

    pub async fn entries(&self, id: &ThreadId) -> Vec<viz_app::protocol::Entry> {
        self.client
            .call(methods::ThreadEntries {
                id: id.clone(),
                cursor: EntryCursor::Latest,
                limit: Some(200),
            })
            .await
            .expect("thread entries")
            .entries
    }

    pub async fn prompt_texts(&self, id: &ThreadId) -> Vec<String> {
        self.entries(id)
            .await
            .into_iter()
            .filter_map(|entry| match entry.data {
                EntryData::Prompt { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    pub async fn wait_prompts(&self, id: &ThreadId, expected: usize) -> Vec<String> {
        timeout(PATIENCE, async {
            loop {
                let texts = self.prompt_texts(id).await;
                if texts.len() == expected {
                    return texts;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("timed out waiting for prompts")
    }

    pub async fn wait_entry_text(&self, id: &ThreadId, needle: &str) {
        timeout(PATIENCE, async {
            loop {
                if self
                    .entries(id)
                    .await
                    .iter()
                    .any(|entry| matches!(&entry.data, EntryData::Text { text } if text.contains(needle)))
                {
                    return;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for transcript text {needle:?}"));
    }

    pub fn thread_count(&self) -> usize {
        self.client.snapshot().workspace.threads().len()
    }

    pub async fn wait_thread_count(&self, expected: usize) -> Vec<ThreadKey> {
        timeout(PATIENCE, async {
            loop {
                let snapshot = self.client.snapshot();
                let threads: Vec<ThreadKey> = snapshot
                    .workspace
                    .threads()
                    .iter()
                    .map(|thread| ThreadKey::new(EnvId::local(), thread.id.clone()))
                    .collect();
                if threads.len() == expected {
                    return threads;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("timed out waiting for thread count")
    }

    pub async fn shutdown(&mut self) {
        self.client.close();
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
    }

    pub async fn restart(&mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        let server = Server::start(Some(&self.config))
            .await
            .expect("restart daemon");
        self.server = Some(server);
    }

    pub async fn wait_connected(&self) {
        timeout(PATIENCE, self.client.wait_connected())
            .await
            .expect("connect timeout")
            .expect("connected");
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.client.close();
    }
}

pub fn write_client_config(
    root: &Path,
    local_socket: &Path,
    state_dir: &Path,
    studio_socket: Option<&Path>,
) -> PathBuf {
    let string = |value: &str| serde_json::to_string(value).expect("toml string");
    let mut text = format!(
        "[server]\nstate_dir = {}\nsocket = {}\n\n[client]\nenvironment = \"local\"\n",
        string(&state_dir.to_string_lossy()),
        string(&local_socket.to_string_lossy()),
    );
    if let Some(studio) = studio_socket {
        let _written = write!(
            text,
            "\n[environments.studio]\nendpoint = {}\n",
            string(&format!("unix:{}", studio.display())),
        );
    }
    let path = root.join("client.toml");
    fs::write(&path, text).expect("write client config");
    path
}

pub fn seed_drafts(
    client_config: &Path,
    thread: Option<&ThreadKey>,
    thread_text: &str,
    env: &EnvId,
    new_text: &str,
) {
    let root = StateRoot::load(Some(client_config)).expect("state root");
    let mut drafts = Drafts::load(&root).expect("drafts");
    if let Some(key) = thread {
        let _revision = drafts.set_text(&DraftTarget::Thread(key.clone()), thread_text);
    }
    let _revision = drafts.set_text(&DraftTarget::New(env.clone()), new_text);
    drafts.save(&root).expect("save seeds");
}

pub fn load_drafts(client_config: &Path) -> Drafts {
    let root = StateRoot::load(Some(client_config)).expect("state root");
    Drafts::load(&root).expect("drafts")
}

pub mod proxy;
pub use proxy::{Proxy, ProxySpec};

#[derive(Debug, Clone)]
pub struct Frame {
    pub text: String,
}

impl Frame {
    /// An open thread, connected and not running a turn.
    pub fn idle_thread(&self) -> bool {
        self.text.contains("ctrl+p commands")
            && !self.text.contains("offline")
            && !self.text.contains("interrupt")
            && !self.text.contains("Ask anything…")
    }

    /// The home screen, connected.
    pub fn home(&self) -> bool {
        self.text.contains("Ask anything…") && !self.text.contains("offline")
    }
}

pub struct TuiHarness {
    events: Option<mpsc::UnboundedSender<io::Result<Event>>>,
    frames: mpsc::UnboundedReceiver<Frame>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    pub last: Option<Frame>,
}

impl TuiHarness {
    pub fn start(
        config: PathBuf,
        initial_env: EnvId,
        thread: Option<ThreadId>,
        prompt: Option<String>,
        width: u16,
        height: u16,
    ) -> Self {
        Self::start_with_editor(config, initial_env, thread, prompt, width, height, |text| {
            Ok(Ok(text.to_owned()))
        })
    }

    pub fn start_with_editor<E>(
        config: PathBuf,
        initial_env: EnvId,
        thread: Option<ThreadId>,
        prompt: Option<String>,
        width: u16,
        height: u16,
        editor: E,
    ) -> Self
    where
        E: FnMut(&str) -> io::Result<io::Result<String>> + Send + 'static,
    {
        Self::start_with_editor_and_images(
            config,
            initial_env,
            thread,
            prompt,
            width,
            height,
            editor,
            viz_tui::Images::headless(),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test harness seam mirrors the runtime seam with explicit image cache"
    )]
    pub fn start_with_editor_and_images<E>(
        config: PathBuf,
        initial_env: EnvId,
        thread: Option<ThreadId>,
        prompt: Option<String>,
        width: u16,
        height: u16,
        editor: E,
        images: viz_tui::Images,
    ) -> Self
    where
        E: FnMut(&str) -> io::Result<io::Result<String>> + Send + 'static,
    {
        let (events_tx, events_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let (frames_tx, frames_rx) = mpsc::unbounded_channel::<Frame>();
        let backend = CaptureBackend::new(width, height, frames_tx);
        let stream = futures_util::stream::unfold(events_rx, |mut rx| async move {
            rx.recv().await.map(|event| (event, rx))
        });
        let task = tokio::spawn(viz_tui::run_with_images(
            Some(config),
            initial_env,
            thread,
            prompt,
            backend,
            stream,
            editor,
            images,
        ));
        Self {
            events: Some(events_tx),
            frames: frames_rx,
            task: Some(task),
            last: None,
        }
    }

    pub fn start_with_images(
        config: PathBuf,
        initial_env: EnvId,
        thread: Option<ThreadId>,
        prompt: Option<String>,
        width: u16,
        height: u16,
        images: viz_tui::Images,
    ) -> Self {
        Self::start_with_editor_and_images(
            config,
            initial_env,
            thread,
            prompt,
            width,
            height,
            |text| Ok(Ok(text.to_owned())),
            images,
        )
    }

    pub fn key(&self, code: KeyCode) {
        self.key_mod(code, KeyModifiers::NONE);
    }

    pub fn key_mod(&self, code: KeyCode, modifiers: KeyModifiers) {
        let _ignored = self
            .events
            .as_ref()
            .expect("events closed")
            .send(Ok(Event::Key(KeyEvent::new(code, modifiers))));
    }

    /// Types `ctrl+x`, then `ch`.
    pub fn leader(&self, ch: char) {
        self.key_mod(KeyCode::Char('x'), KeyModifiers::CONTROL);
        self.key(KeyCode::Char(ch));
    }

    /// Runs the command titled `title` from the palette.
    pub async fn run_command(&mut self, title: &str) {
        self.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
        self.wait_text("Commands").await;
        self.paste(title);
        self.key(KeyCode::Enter);
    }

    /// Opens the thread titled `title` from the thread switcher.
    pub async fn open_thread(&mut self, title: &str) {
        self.key_mod(KeyCode::Char('o'), KeyModifiers::CONTROL);
        self.wait_text("Threads").await;
        self.paste(title);
        self.wait_text(title).await;
        self.key(KeyCode::Enter);
        self.wait_frame(|frame| !frame.text.contains("Threads"))
            .await;
    }

    pub fn type_text(&self, text: &str) {
        for ch in text.chars() {
            self.key(KeyCode::Char(ch));
        }
    }

    pub fn paste(&self, text: &str) {
        let _ignored = self
            .events
            .as_ref()
            .expect("events closed")
            .send(Ok(Event::Paste(text.to_owned())));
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
            assert!(
                !remaining.is_zero(),
                "timed out waiting for frame; last:\n{}",
                self.last
                    .as_ref()
                    .map_or("<none>", |frame| frame.text.as_str())
            );
            let frame = match timeout(remaining, self.frames.recv()).await {
                Ok(Some(frame)) => frame,
                Ok(None) => panic!(
                    "frames closed; last:\n{}",
                    self.last
                        .as_ref()
                        .map_or("<none>", |frame| frame.text.as_str())
                ),
                Err(elapsed) => panic!(
                    "frame timeout ({elapsed:?}); last:\n{}",
                    self.last
                        .as_ref()
                        .map_or("<none>", |frame| frame.text.as_str())
                ),
            };
            self.last = Some(frame.clone());
            if predicate(&frame) {
                return frame;
            }
        }
    }

    pub async fn wait_text(&mut self, needle: &str) -> Frame {
        self.wait_frame(|frame| frame.text.contains(needle)).await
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

    pub async fn finish(mut self) -> anyhow::Result<()> {
        drop(self.events.take());
        let task = self.task.take().expect("runtime task");
        timeout(PATIENCE, task)
            .await
            .expect("runtime exit timeout")
            .expect("runtime join")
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
        let area = buffer.area;
        let text = (area.y..area.bottom())
            .map(|y| {
                let mut line = String::new();
                for x in area.x..area.right() {
                    line.push_str(buffer[(x, y)].symbol());
                }
                line.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let _ignored = self.frames.send(Frame { text });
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
