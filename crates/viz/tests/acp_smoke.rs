//! Exercise the real server and client across the ACP process boundary.
#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use std::{
    collections::BTreeMap,
    env,
    fmt::Write as _,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use tokio::{
    io::{
        AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
        BufReader,
    },
    process::{Child, Command},
    time,
};
use viz_client::{
    Change, Client, Endpoint, Error, HydrateThreadState, PeerIdentity, SessionEvent, SessionHandle,
    core::{Core, Effect, Msg},
    draft::{DraftData, DraftEffect, DraftMsg, Edit, Store, SubmissionEffect, SubmissionMsg},
    protocol::{
        AnswerRequest, Body, Caller, ConfigOption, ConfigureThread, CreateProject, DeleteThread,
        Entry, EntryAnchor, EntryData, EntryId, EnvironmentId, EnvironmentList, FormValue, HELLO,
        Harness, HarnessOptions, HarnessRequestId, Hello, HelloError, HelloRequest, HostId,
        IdempotencyKey, LaunchIdentity, LaunchThread, Launched, ListEntries, ListEnvironments,
        ListRequests, ListThreads, LiveTurn, Method as _, OptionChange, OptionRole, OptionValue,
        PROTOCOL_VERSION, Patch, Placement, Prompt, PromptCause, PromptRef, ReadThreadState,
        RenameProject, RequestAnswer, RequestBody, RequestBodyView, RetrySetup, RunEnd,
        RunFailureCertainty, RunFailureReason, RunId, RunState, RunStatus, SendInput,
        SetupFailureReason, StopReason, StopScope, StopThread, ThreadChange, ThreadId, ThreadList,
        ThreadState, ThreadStatus, ToolCall, TranscriptEntry, UpdateThread, WaitEnd, WaitThread,
        WaitUntil, WatchGeneration, WatchWorkspace, WireBytes, WorktreeTarget, decode, encode,
        limits,
        rpc::{ErrorCode, RequestFrame, ResponseFrame, RpcErrorData, ServerFrame},
    },
};

fn pack_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(
        &u32::try_from(payload.len())
            .expect("frame fits u32")
            .to_be_bytes(),
    );
    out.extend_from_slice(payload);
    out
}

async fn write_raw_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    writer.write_all(&pack_frame(payload)).await?;
    Ok(())
}

async fn read_raw_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut header = [0_u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let len = usize::try_from(u32::from_be_bytes(header))?;
    let mut body = vec![0_u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

/// `viz` exit statuses the tests branch on, as `viz --help` lists them.
const EXIT_QUESTION: i32 = 6;
const EXIT_TIMED_OUT: i32 = 7;
const EXIT_NOT_FOUND: i32 = 8;
const EXIT_CONFLICT: i32 = 10;
const EXIT_PARTIAL: i32 = 11;

/// An isolated viz daemon whose state survives restarts within one test.
struct Daemon {
    root: tempfile::TempDir,
    config: PathBuf,
    socket: viz_config::SocketPath,
    database: PathBuf,
}

/// Creates an isolated `viz` subprocess command while forwarding LLVM coverage
/// profile output when running under `cargo llvm-cov`.
fn viz_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_viz"));
    command.env_clear();
    if let Some(profile) = env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

impl Daemon {
    fn new() -> Result<Self> {
        Self::named("smoke")
    }

    fn named(environment: &str) -> Result<Self> {
        Self::setup(environment, "", "", false)
    }

    fn with_other_harness() -> Result<Self> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
        let other = format!(
            "[server.harnesses.other]\ncommand = \"python3\"\nargs = [ {} ]\n",
            toml_string(&fixture)?
        );
        Self::configured("continued", "default_harness = \"echo\"\n", &other)
    }

    /// A daemon whose echo harness speaks ACP v2.
    fn v2() -> Result<Self> {
        let daemon = Self::named("v2")?;
        let fixture =
            toml_string(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py"))?;
        let config = fs::read_to_string(&daemon.config)?;
        let v2 = config.replace(
            &format!("args = [ {fixture} ]"),
            &format!("args = [ {fixture}, \"--protocol=2\" ]"),
        );
        ensure!(v2 != config, "the echo harness arguments were not found");
        fs::write(&daemon.config, v2)?;
        Ok(daemon)
    }

    /// A daemon whose echo harness does not start until the returned release
    /// file exists, so a catalog probe stays in flight until a test allows it.
    fn gated() -> Result<(Self, PathBuf)> {
        let daemon = Self::named("gated")?;
        let root = daemon.root.path();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
        let release = root.join("release-harness");
        let script = root.join("gated-harness.sh");
        fs::write(
            &script,
            "#!/bin/sh\nwhile [ ! -e \"$1\" ]; do sleep 0.02; done\nexec python3 \"$2\"\n",
        )?;
        let old = format!(
            "command = \"python3\"\nargs = [ {} ]\n",
            toml_string(&fixture)?
        );
        let config = fs::read_to_string(&daemon.config)?;
        ensure!(
            config.contains(&old),
            "the echo harness declaration was not found"
        );
        let new = format!(
            "command = \"sh\"\nargs = [ {}, {}, {} ]\n",
            toml_string(&script)?,
            toml_string(&release)?,
            toml_string(&fixture)?,
        );
        fs::write(&daemon.config, config.replace(&old, &new))?;
        Ok((daemon, release))
    }

    /// The prompts the v2 echo harness in `cwd` logged to `log`, in order:
    /// `executed`, or `deduplicated` by their idempotency key.
    fn v2_prompts(cwd: &Path, log: &str) -> Result<Vec<String>> {
        match fs::read_to_string(cwd.join(format!(".echo-acp-v2-{log}"))) {
            Ok(log) => log
                .lines()
                .map(|line| Ok(serde_json::from_str(line)?))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    /// A daemon with one harness that exits until `fixed` exists, for setup
    /// failure and retry tests.
    fn broken() -> Result<Self> {
        Self::setup("broken", "", "", true)
    }

    /// A daemon with extra server and harness configuration.
    fn configured(environment: &str, server_extra: &str, harness_extra: &str) -> Result<Self> {
        Self::setup(environment, server_extra, harness_extra, false)
    }

    fn setup(
        environment: &str,
        server_extra: &str,
        harness_extra: &str,
        broken: bool,
    ) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let socket = viz_config::SocketPath::new(root.path().join("viz.sock"))?;
        let state = root.path().join("state");
        let database = state.join(environment).join("viz.sqlite");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
        let config = root.path().join("config.toml");
        let mut contents = format!(
            "[server]\nenvironment = \"{environment}\"\nsocket = {}\nstate_dir = {}\ncwd = {}\n{server_extra}",
            toml_string(socket.as_path())?,
            toml_string(&state)?,
            toml_string(root.path())?,
        );
        write!(
            contents,
            "[server.harnesses.echo]\ncommand = \"python3\"\nargs = [ {} ]\n{harness_extra}",
            toml_string(&fixture)?,
        )?;
        if broken {
            contents.push_str(
                "[server.harnesses.missing]\ncommand = \"/nonexistent/viz-missing-harness\"\n",
            );
            let script = root.path().join("broken-harness.sh");
            fs::write(
                &script,
                "#!/bin/sh\n\
                 if [ \"$(pwd -P)\" = \"$5\" ]; then exit 1; fi\n\
                 printf 'attempt\\n' >> \"$1\"\n\
                 if [ -e \"$2\" ]; then exec python3 \"$3\"; fi\n\
                 if [ -e \"$4\" ]; then sleep 5; fi\nexit 1\n",
            )?;
            write!(
                contents,
                "[server.harnesses.broken]\ncommand = \"sh\"\nargs = [ {}, {}, {}, {}, {}, {} ]\n",
                toml_string(&script)?,
                toml_string(&root.path().join("attempts"))?,
                toml_string(&root.path().join("fixed"))?,
                toml_string(&fixture)?,
                toml_string(&root.path().join("stall"))?,
                toml_string(&root.path().canonicalize()?)?,
            )?;
        }
        fs::write(&config, contents)?;
        Ok(Self {
            root,
            config,
            socket,
            database,
        })
    }

    fn declare(&self, declarations: &str) -> Result<()> {
        let config = fs::read_to_string(&self.config)?;
        fs::write(&self.config, format!("{config}\n{declarations}\n"))?;
        Ok(())
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::Unix(self.socket.clone())
    }

    /// Runs the `viz` CLI against this daemon, as an agent's shell would,
    /// and returns its standard output.
    async fn cli(&self, args: &[&str]) -> Result<String> {
        let output = self.cli_status(args).await?;
        ensure!(
            output.status.success(),
            "viz {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    /// Runs the `viz` CLI with `--json` output, and returns its exit status
    /// and the JSON it printed, whether or not it succeeded.
    async fn cli_json(&self, args: &[&str]) -> Result<(Option<i32>, serde_json::Value)> {
        let output = self.cli_status(args).await?;
        let printed = serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "viz {} printed no JSON: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
        Ok((output.status.code(), printed))
    }

    /// Runs the `viz` CLI from the daemon's root, which is also `HOME`, so a
    /// launch without `--project` gets the server's scratch folder.
    async fn cli_status(&self, args: &[&str]) -> Result<std::process::Output> {
        viz_command()
            .args(args)
            .current_dir(self.root.path())
            .env("VIZ_SOCKET", self.socket.as_path())
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path())
            .stdin(Stdio::null())
            .output()
            .await
            .context("running the viz CLI")
    }

    /// Runs `viz mcp` with `binding`, as a harness would, against this
    /// daemon's config, and calls `agent_list` through it. Returns how it
    /// exited, its reply, and what it reported.
    async fn mcp(&self, binding: &str) -> Result<(std::process::ExitStatus, String, String)> {
        let mut relay = viz_command()
            .arg("--config")
            .arg(&self.config)
            .arg("mcp")
            .current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("XDG_RUNTIME_DIR", self.root.path())
            .env("VIZ_BINDING", binding)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("running viz mcp")?;
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "agent_list", "arguments": {} },
        });
        let mut stdin = relay.stdin.take().context("viz mcp has no stdin")?;
        match stdin.write_all(format!("{call}\n").as_bytes()).await {
            // A refused relay may exit before it reads.
            Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
                return Err(error.into());
            }
            _ => {}
        }
        let stdout = relay.stdout.take().context("viz mcp has no stdout")?;
        let mut reply = String::new();
        BufReader::new(stdout).read_line(&mut reply).await?;
        // Closing its input ends the session.
        drop(stdin);
        let output = relay
            .wait_with_output()
            .await
            .context("waiting for viz mcp")?;
        Ok((output.status, reply, String::from_utf8(output.stderr)?))
    }

    fn command(&self) -> Result<Command> {
        let mut command = viz_command();
        command
            .arg("server")
            .arg("--config")
            .arg(&self.config)
            .env(
                "PATH",
                env::var_os("PATH").context("Python 3 must be on PATH")?,
            )
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path())
            .env("XDG_STATE_HOME", self.root.path())
            .env("XDG_RUNTIME_DIR", self.root.path())
            .env("TMPDIR", self.root.path())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        Ok(command)
    }

    fn spawn(&self) -> Result<Child> {
        self.command()?
            .spawn()
            .context("starting isolated viz server")
    }

    fn link_peer(&self, name: &str, socket: &Path) -> Result<()> {
        self.append(&format!(
            "\n[environments.{name}]\nendpoint = \"unix:{}\"\n",
            socket.display()
        ))
    }

    fn append(&self, settings: &str) -> Result<()> {
        let mut config = fs::read_to_string(&self.config)?;
        config.push_str(settings);
        fs::write(&self.config, config)?;
        Ok(())
    }
}

/// A test client: one direct RPC connection for commands, plus an optional
/// owning connection task when a test needs sequenced watches.
struct TestClient {
    connection: viz_client::Connection,
    endpoint: Endpoint,
    session: Option<TestSession>,
}

struct TestSession {
    handle: SessionHandle,
    events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    workspace: Option<viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>>,
    thread: Option<viz_client::ConnectedThread>,
    connected: bool,
}

impl TestClient {
    async fn connect(endpoint: &Endpoint, environment: Option<&str>) -> Result<Self> {
        let connection = Client::connect(endpoint, environment).await?;
        Ok(Self {
            connection,
            endpoint: endpoint.clone(),
            session: None,
        })
    }

    const fn hello(&self) -> &Hello {
        &self.connection.hello
    }

    fn requests(&self) -> Client {
        self.connection.client.clone()
    }

    fn live_client(&self) -> Result<Client> {
        self.session
            .as_ref()
            .and_then(|session| session.handle.live())
            .map(|live| live.client)
            .context("the test session is not live")
    }

    async fn request<M: viz_client::protocol::Method>(
        &self,
        params: &M,
    ) -> viz_client::Result<M::Response> {
        self.connection.client.request(params).await
    }

    async fn hydrate_thread_state(
        &self,
        thread: ThreadId,
        state: &mut ThreadState,
    ) -> viz_client::Result<()> {
        state
            .hydrate_thread_state(&self.connection.client, thread)
            .await
    }

    async fn start_session(&mut self, selected: Option<ThreadId>) -> Result<()> {
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let handle = SessionHandle::start(Ok(self.endpoint.clone()), selected, move |event| {
            if events.send(event).is_err() {
                eprintln!("a session event arrived after the test stopped reading");
            }
        });
        self.session = Some(TestSession {
            handle,
            events: receiver,
            workspace: None,
            thread: None,
            connected: false,
        });
        self.wait_connected().await
    }

    async fn ensure_session(&mut self) -> Result<()> {
        if self.session.is_none() {
            self.start_session(None).await?;
        } else if !self
            .session
            .as_ref()
            .is_some_and(|session| session.connected)
        {
            self.wait_connected().await?;
        }
        Ok(())
    }

    async fn wait_connected(&mut self) -> Result<()> {
        loop {
            let event = self
                .session
                .as_mut()
                .context("the test session disappeared")?
                .next_event()
                .await
                .context("the test session ended before connecting")?;
            match event {
                SessionEvent::Connected { .. } => return Ok(()),
                SessionEvent::Disconnected { error, .. } => return Err(error.into()),
                SessionEvent::Fatal(detail) => bail!("the test session failed: {detail}"),
                SessionEvent::Endpoint(_)
                | SessionEvent::Change { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        }
    }

    async fn wait_for_tool(&mut self, thread: ThreadId, title: &str) -> Result<()> {
        loop {
            if self
                .session
                .as_ref()
                .and_then(|session| session.thread.as_ref())
                .is_some_and(|baseline| {
                    baseline.thread == thread && has_tool_title(&baseline.state.page.entries, title)
                })
            {
                return Ok(());
            }
            let event = self
                .session
                .as_mut()
                .context("the test session disappeared")?
                .next_event()
                .await
                .context("the test session ended before the fixture reached its marker")?;
            match event {
                SessionEvent::Change {
                    change:
                        Change::Thread {
                            thread: changed,
                            change: ThreadChange::Upsert(entries),
                            ..
                        },
                    ..
                } if changed == thread && has_tool_title(&entries, title) => return Ok(()),
                SessionEvent::Disconnected { error, .. } => return Err(error.into()),
                SessionEvent::Fatal(detail) => bail!("the test session failed: {detail}"),
                SessionEvent::Endpoint(_)
                | SessionEvent::Connected { .. }
                | SessionEvent::Change { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        }
    }

    async fn wait_disconnected(&mut self) -> Result<()> {
        loop {
            let event = self
                .session
                .as_mut()
                .context("the test session disappeared")?
                .next_event()
                .await
                .context("the test session ended before reporting a disconnect")?;
            match event {
                SessionEvent::Disconnected { was_connected, .. } => {
                    ensure!(
                        was_connected,
                        "the session was not connected when it dropped"
                    );
                    return Ok(());
                }
                SessionEvent::Fatal(detail) => bail!("the test session failed: {detail}"),
                SessionEvent::Endpoint(_)
                | SessionEvent::Connected { .. }
                | SessionEvent::Change { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        }
    }

    async fn watch_workspace(
        &mut self,
    ) -> Result<viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>> {
        self.ensure_session().await?;
        self.session
            .as_ref()
            .and_then(|session| session.workspace.clone())
            .context("the session has no workspace baseline")
    }

    async fn watch_thread(&mut self, thread: ThreadId) -> Result<Option<Change>> {
        self.ensure_session().await?;
        let request = self
            .session
            .as_ref()
            .context("the test session disappeared")?
            .handle
            .watch_thread(thread);
        loop {
            let event = self
                .session
                .as_mut()
                .context("the test session disappeared")?
                .next_event()
                .await
                .context("the test session ended while watching a thread")?;
            match event {
                SessionEvent::Change {
                    change:
                        Change::ThreadSnapshot {
                            request: answered,
                            thread: watched,
                            state,
                        },
                    ..
                } if answered == request && watched == thread => {
                    return Ok(Some(Change::ThreadSnapshot {
                        request: answered,
                        thread: watched,
                        state,
                    }));
                }
                SessionEvent::WatchThreadFailed {
                    thread: failed,
                    error,
                    ..
                } if failed == thread => return Err(error.into()),
                SessionEvent::Disconnected { error, .. } => return Err(error.into()),
                SessionEvent::Fatal(detail) => bail!("the test session failed: {detail}"),
                SessionEvent::Endpoint(_)
                | SessionEvent::Connected { .. }
                | SessionEvent::Change { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        }
    }

    async fn recv(&mut self) -> Option<Change> {
        self.session.as_mut()?.recv_change().await
    }

    async fn next_head(
        &mut self,
        id: viz_client::protocol::ProjectId,
    ) -> Result<viz_client::protocol::CheckoutHead> {
        use viz_client::protocol::WorkspaceChange;

        loop {
            let incoming = self.recv().await.context("closed directory watch")?;
            let Change::Workspace { changes, .. } = incoming else {
                continue;
            };
            for change in changes {
                if let WorkspaceChange::ProjectUpsert { project } = change
                    && project.id == id
                {
                    return Ok(project.head);
                }
            }
        }
    }

    async fn restore_watches(&mut self, selected: Option<ThreadId>) -> Result<RestoredWatches> {
        self.start_session(selected).await?;
        let session = self
            .session
            .as_ref()
            .context("the test session disappeared")?;
        Ok(RestoredWatches {
            workspace: session
                .workspace
                .clone()
                .context("the session has no workspace baseline")?,
            thread: session.thread.clone(),
        })
    }
}

impl Drop for TestClient {
    fn drop(&mut self) {
        self.connection.client.close();
    }
}

impl TestSession {
    async fn next_event(&mut self) -> Option<SessionEvent> {
        let event = self.events.recv().await?;
        match &event {
            SessionEvent::Connected {
                workspace, thread, ..
            } => {
                self.workspace = Some(workspace.clone());
                self.thread.clone_from(thread);
                self.connected = true;
            }
            SessionEvent::Disconnected { .. } | SessionEvent::Fatal(_) => self.connected = false,
            SessionEvent::Change { change, .. } => {
                if let Change::ThreadSnapshot {
                    request,
                    thread,
                    state,
                } = change
                {
                    self.thread = Some(viz_client::ConnectedThread {
                        request: *request,
                        thread: *thread,
                        state: state.clone(),
                    });
                }
            }
            SessionEvent::Endpoint(_)
            | SessionEvent::WatchThreadFailed { .. }
            | SessionEvent::WatchGitFailed { .. } => {}
        }
        Some(event)
    }

    async fn recv_change(&mut self) -> Option<Change> {
        loop {
            match self.next_event().await? {
                SessionEvent::Change { change, .. } => return Some(change),
                SessionEvent::Disconnected { .. } | SessionEvent::Fatal(_) => return None,
                SessionEvent::Endpoint(_)
                | SessionEvent::Connected { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        }
    }
}

/// The workspace and selected thread re-established after a restart.
struct RestoredWatches {
    workspace: viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>,
    thread: Option<viz_client::ConnectedThread>,
}

/// A session whose first `Connected` callback stalls. Holding the connection
/// task still while another connection commits enough changes overflows the
/// real notification inbox and exercises the session's own reconnect path.
struct SlowSession {
    handle: SessionHandle,
    events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
}

impl SlowSession {
    fn start(endpoint: &Endpoint, selected: Option<ThreadId>) -> (Self, Arc<AtomicBool>) {
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(AtomicBool::new(false));
        let callback_gate = Arc::clone(&gate);
        let delayed = Arc::new(AtomicBool::new(false));
        let callback_delayed = Arc::clone(&delayed);
        let handle = SessionHandle::start(Ok(endpoint.clone()), selected, move |event| {
            let connected = matches!(&event, SessionEvent::Connected { .. });
            if events.send(event).is_err() {
                eprintln!("a session event arrived after the test stopped reading");
            }
            if connected && !callback_delayed.swap(true, Ordering::SeqCst) {
                while !callback_gate.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }
        });
        (
            Self {
                handle,
                events: receiver,
            },
            gate,
        )
    }

    async fn wait_connected(&mut self) -> Result<SessionEvent> {
        loop {
            let event = self
                .events
                .recv()
                .await
                .context("the slow session ended before connecting")?;
            match event {
                SessionEvent::Connected { .. } => return Ok(event),
                SessionEvent::Fatal(detail) => bail!("the slow session failed: {detail}"),
                SessionEvent::Disconnected { .. }
                | SessionEvent::Endpoint(_)
                | SessionEvent::Change { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        }
    }
}

/// A Unix socket in front of the daemon whose first connection holds its
/// request for a continuation page of the workspace baseline until released,
/// so commits can overflow the baseline's pinned subscription between two
/// real pages.
struct PageHold {
    endpoint: Endpoint,
    held: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
}

type Hold = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

impl PageHold {
    fn start(listen: PathBuf, upstream: PathBuf) -> Result<Self> {
        let listener = tokio::net::UnixListener::bind(&listen)?;
        let (notify_held, held) = tokio::sync::oneshot::channel();
        let (release, wait_for_release) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut first_connection = Some((notify_held, wait_for_release));
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(Self::forward(
                    client,
                    upstream.clone(),
                    first_connection.take(),
                ));
            }
        });
        Ok(Self {
            endpoint: Endpoint::Unix(viz_config::SocketPath::new(listen)?),
            held,
            release,
        })
    }

    /// Copies one connection both ways, pausing at the first continuation
    /// page request when this connection carries the hold.
    async fn forward(
        client: tokio::net::UnixStream,
        upstream: PathBuf,
        mut hold: Option<Hold>,
    ) -> Result<()> {
        let server = tokio::net::UnixStream::connect(&upstream).await?;
        let (mut client_read, mut client_write) = client.into_split();
        let (mut server_read, mut server_write) = server.into_split();
        tokio::spawn(async move { tokio::io::copy(&mut server_read, &mut client_write).await });
        while let Some(frame) = read_raw_frame(&mut client_read).await? {
            if let Some((held, release)) = hold.take_if(|_| Self::requests_next_page(&frame)) {
                ensure!(
                    held.send(()).is_ok(),
                    "the test stopped waiting for the page"
                );
                release.await?;
            }
            write_raw_frame(&mut server_write, &frame).await?;
        }
        server_write.shutdown().await?;
        Ok(())
    }

    fn requests_next_page(frame: &[u8]) -> bool {
        decode::<RequestFrame>(frame).is_ok_and(|request| {
            request.method == WatchWorkspace::NAME
                && request
                    .params::<WatchWorkspace>()
                    .is_ok_and(|params| params.next)
        })
    }
}

/// A Unix socket in front of the daemon which holds the first workspace watch
/// request until released, so a catalog probe can finish before the
/// subscription reaches the server.
struct WatchHold {
    endpoint: Endpoint,
    held: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
}

impl WatchHold {
    fn start(listen: PathBuf, upstream: PathBuf) -> Result<Self> {
        let listener = tokio::net::UnixListener::bind(&listen)?;
        let (notify_held, held) = tokio::sync::oneshot::channel();
        let (release, wait_for_release) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut first_connection = Some((notify_held, wait_for_release));
            while let Ok((client, _)) = listener.accept().await {
                tokio::spawn(Self::forward(
                    client,
                    upstream.clone(),
                    first_connection.take(),
                ));
            }
        });
        Ok(Self {
            endpoint: Endpoint::Unix(viz_config::SocketPath::new(listen)?),
            held,
            release,
        })
    }

    async fn forward(
        client: tokio::net::UnixStream,
        upstream: PathBuf,
        mut hold: Option<Hold>,
    ) -> Result<()> {
        let server = tokio::net::UnixStream::connect(&upstream).await?;
        let (mut client_read, mut client_write) = client.into_split();
        let (mut server_read, mut server_write) = server.into_split();
        tokio::spawn(async move { tokio::io::copy(&mut server_read, &mut client_write).await });
        while let Some(frame) = read_raw_frame(&mut client_read).await? {
            if let Some((held, release)) = hold.take_if(|_| Self::watches_workspace(&frame)) {
                ensure!(
                    held.send(()).is_ok(),
                    "the test stopped waiting for the workspace watch"
                );
                release.await?;
            }
            write_raw_frame(&mut server_write, &frame).await?;
        }
        server_write.shutdown().await?;
        Ok(())
    }

    fn watches_workspace(frame: &[u8]) -> bool {
        decode::<RequestFrame>(frame).is_ok_and(|request| request.method == WatchWorkspace::NAME)
    }
}

/// Retries until the daemon accepts connections, failing if it exits first.
async fn connect(server: &mut Child, endpoint: &Endpoint) -> Result<TestClient> {
    loop {
        if let Ok(client) = TestClient::connect(endpoint, None).await {
            return Ok(client);
        }
        if let Some(status) = server.try_wait()? {
            bail!("viz server exited before accepting connections: {status}");
        }
        time::sleep(Duration::from_millis(25)).await;
    }
}

async fn stop(server: &mut Child) -> Result<()> {
    if server.try_wait()?.is_none() {
        server
            .kill()
            .await
            .context("stopping isolated viz server")?;
    }
    Ok(())
}

#[tokio::test]
async fn prompt_history_and_approval() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = loop {
            if let Ok(client) = TestClient::connect(&endpoint, None).await {
                break client;
            }
            if let Some(status) = server.try_wait()? {
                bail!("viz server exited before accepting connections: {status}");
            }
            time::sleep(Duration::from_millis(25)).await;
        };
        client.watch_workspace().await?;
        let launched = client.request(&LaunchThread::default()).await?;
        ensure!(
            matches!(
                client.watch_thread(launched.thread).await?,
                Some(Change::ThreadSnapshot { thread, .. }) if thread == launched.thread
            ),
            "thread watch did not return the selected thread's baseline"
        );
        let other = client.request(&LaunchThread::default()).await?;
        for thread in [other.thread, launched.thread] {
            ensure!(
                matches!(
                    client.watch_thread(thread).await?,
                    Some(Change::ThreadSnapshot { thread: watched, .. }) if watched == thread
                ),
                "replacement watch did not return the requested baseline"
            );
        }
        let client = restore_prompt(client, endpoint, launched.thread).await?;
        permissions_auto_approve(&client, launched.thread).await?;
        transfer_attachment(&client, launched.thread).await?;
        pills_reach_the_harness_by_name(&client, launched.thread).await?;
        authentication_failure_is_recorded(&client, launched.thread).await
    })
    .await;
    stop(&mut server).await?;
    result.context("ACP smoke test timed out")?
}

#[tokio::test]
async fn keyed_submissions_replay_across_daemon_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let key = IdempotencyKey::generate();
        let launch = LaunchThread {
            identity: LaunchIdentity::keyed(key.clone()),
            prompt: Some(Prompt::new("first prompt")),
            ..LaunchThread::default()
        };
        let (launched, replayed) =
            tokio::try_join!(client.request(&launch), client.request(&launch))?;
        ensure!(replayed == launched, "two launches committed under one key");
        let thread = launched.thread;
        let run = launched.run.context("launch did not create a run")?;
        let answer = wait_answer(&client, thread, run).await?;
        ensure!(answer == "echo: first prompt", "{answer:?}");

        let input = SendInput {
            thread,
            prompt: Some(Prompt::new("second prompt")),
            request_id: Some(IdempotencyKey::generate()),
        };
        ensure!(
            client
                .request(&SendInput {
                    request_id: Some(key),
                    ..input.clone()
                })
                .await
                .is_err(),
            "a launch's key was accepted for a send"
        );
        let sent = client.request(&input).await?;
        ensure!(
            client.request(&input).await? == sent,
            "retry enqueued a second send"
        );
        ensure!(wait_answer(&client, thread, sent.run).await? == "echo: second prompt");

        stop(&mut server).await?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        ensure!(
            client.request(&launch).await? == launched,
            "launch idempotency lost after restart"
        );
        ensure!(
            client.request(&input).await? == sent,
            "send idempotency lost after restart"
        );

        check_request_namespaces(&daemon.endpoint(), &launch, launched).await
    })
    .await;
    stop(&mut server).await?;
    result.context("keyed submission idempotency test timed out")?
}

/// A keyed launch's receipt outlives its deleted thread: retrying the same
/// request replays the original launch without creating another thread, a
/// changed request under the same key is a conflict, and a receipt older than
/// 14 days is pruned so its key is forgotten.
#[tokio::test]
async fn deleted_target_receipt_replays_and_expires_after_fourteen_days() -> Result<()> {
    use viz_client::protocol::ThreadDeleted;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let key = IdempotencyKey::generate();
        let launch = LaunchThread {
            identity: LaunchIdentity::keyed(key.clone()),
            title: Some("receipted".to_owned()),
            prompt: Some(Prompt::new("first prompt")),
            ..LaunchThread::default()
        };
        let launched = client.request(&launch).await?;
        let thread = launched.thread;
        let run = launched.run.context("launch did not create a run")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: first prompt");

        let deleted = client
            .request(&DeleteThread {
                thread,
                remove_worktree: false,
            })
            .await?;
        ensure!(
            deleted == ThreadDeleted::Kept,
            "unexpected deletion: {deleted:?}"
        );

        let replayed = client.request(&launch).await?;
        ensure!(
            replayed == launched,
            "a deleted thread's keyed launch did not replay its receipt: \
             {replayed:?} != {launched:?}"
        );
        let listed = client.request(&ListThreads::default()).await?;
        ensure!(
            listed.threads.is_empty(),
            "replaying a receipt recreated a thread: {:?}",
            listed.threads
        );

        let reused = LaunchThread {
            title: Some("mutated".to_owned()),
            ..launch.clone()
        };
        ensure!(
            matches!(
                client.request(&reused).await,
                Err(Error::Rpc {
                    code: ErrorCode::INVALID_PARAMS,
                    ..
                })
            ),
            "a receipt key was accepted for different parameters"
        );

        let other = client.request(&LaunchThread::default()).await?.thread;
        let reused_command = SendInput {
            thread: other,
            prompt: Some(Prompt::new("different command")),
            request_id: Some(key),
        };
        ensure!(
            matches!(
                client.request(&reused_command).await,
                Err(Error::Rpc {
                    code: ErrorCode::INVALID_PARAMS,
                    ..
                })
            ),
            "a launch receipt key was accepted for a send"
        );

        drop(client);
        stop(&mut server).await?;

        let fifteen_days_ago = unix_ms() - 15 * 24 * 60 * 60 * 1000;
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            sqlx::query("UPDATE receipts SET created_at = ?1")
                .bind(fifteen_days_ago)
                .execute(&mut db)
                .await?;
        }

        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        let relaunched = client.request(&launch).await?;
        ensure!(
            relaunched.thread != thread,
            "an expired receipt still replayed the deleted thread"
        );
        let run = relaunched
            .run
            .context("the expired receipt's retry created no run")?;
        ensure!(
            wait_answer(&client, relaunched.thread, run).await? == "echo: first prompt",
            "the expired receipt's retry did not run"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("deleted-target receipt replay test timed out")?
}

async fn check_request_namespaces(
    endpoint: &Endpoint,
    launch: &LaunchThread,
    launched: Launched,
) -> Result<()> {
    let peer = PeerIdentity {
        source: "idempotency-peer",
        delegation: false,
    };
    let operator = Client::connect_peer(endpoint, "smoke", peer).await?;
    ensure!(operator.request(launch).await? == launched);
    let delegator = Client::connect_peer(
        endpoint,
        "smoke",
        PeerIdentity {
            delegation: true,
            ..peer
        },
    )
    .await?;
    let delegated = delegator
        .request(&LaunchThread {
            identity: LaunchIdentity::Preallocated {
                child: ThreadId::new(),
                parent: ThreadId::new(),
                request_id: launch
                    .identity
                    .request_id()
                    .cloned()
                    .context("the launch is keyed")?,
            },
            ..LaunchThread::default()
        })
        .await?;
    ensure!(
        delegated.thread != launched.thread,
        "the peer collided with the operator's request namespace"
    );
    Ok(())
}

/// ACP failures keep the harness's structured reason and reset time, and viz
/// never resends the prompt after one: the fixture records one invocation.
#[tokio::test]
async fn provider_failures_settle_without_resending_the_prompt() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;

        // claude-agent-acp gives up on a rate limit after retrying the model
        // request. viz records the reset time and presents it as waiting.
        let started = unix_ms();
        let run = send(&client, thread, "rate-limit-reject").await?;
        let (settled, end) = wait_failed(&client, thread, run).await?;
        let failure = settled
            .failure
            .as_ref()
            .context("the rate-limited run had no structured failure")?;
        ensure!(
            failure.reason == RunFailureReason::RateLimited
                && failure.certainty == RunFailureCertainty::PossiblyExecuted,
            "claude rate limit was classified as {failure:?}"
        );
        let retry_at = failure
            .retry_at
            .context("the rate-limited run lost its reset time")?;
        ensure!(
            (retry_at - (started + 3_600_000)).abs() < 120_000,
            "reset time {retry_at} is not near one hour from {started}"
        );
        ensure!(
            attempt_count(&daemon, "rate-limit-reject")? == 1,
            "the prompt was resent after a rate limit: {end:?}"
        );
        ensure!(
            viz_transcript::present::run_error_heading(end.failure.as_ref())
                .starts_with("Waiting until "),
            "a known reset did not read as waiting"
        );

        // A tool call before the failure means the prompt may already have
        // done work. Claude's post-tool error still carries a reset time;
        // codex's categories carry none.
        for (prompt, reason, certainty, has_reset) in [
            (
                "codex-reject",
                RunFailureReason::Transient,
                RunFailureCertainty::PossiblyExecuted,
                false,
            ),
            (
                "rate-limit-tool",
                RunFailureReason::RateLimited,
                RunFailureCertainty::PossiblyExecuted,
                true,
            ),
            (
                "codex-tool",
                RunFailureReason::RateLimited,
                RunFailureCertainty::PossiblyExecuted,
                false,
            ),
        ] {
            // A failed turn can make the next prompt reopen the session with
            // recovery context; each shape gets its own thread.
            let thread = client.request(&LaunchThread::default()).await?.thread;
            let run = send(&client, thread, prompt).await?;
            let (settled, end) = wait_failed(&client, thread, run).await?;
            let failure = settled
                .failure
                .as_ref()
                .with_context(|| format!("{prompt} had no structured failure: {end:?}"))?;
            ensure!(
                failure.reason == reason,
                "{prompt} was classified as {failure:?}"
            );
            ensure!(
                failure.certainty == certainty,
                "{prompt} certainty was {:?}",
                failure.certainty
            );
            ensure!(
                failure.retry_at.is_some() == has_reset,
                "{prompt} reset time was {:?}",
                failure.retry_at
            );
            ensure!(
                attempt_count(&daemon, prompt)? == 1,
                "{prompt} did not fail on exactly one invocation: {end:?}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("failure classification test timed out")?
}

fn unix_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the Unix epoch")
            .as_millis(),
    )
    .expect("current Unix time fits an i64")
}

/// Reads the fixture's per-prompt invocation count. The count is written by
/// the harness before it reports the injected failure, so a resend is visible
/// even when it opens a fresh run, session, or scratch directory.
fn attempt_count(daemon: &Daemon, prompt: &str) -> Result<u64> {
    fn read(directory: &Path, prompt: &str, total: &mut u64) -> Result<()> {
        for entry in fs::read_dir(directory)
            .with_context(|| format!("reading fixture attempts under {}", directory.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                read(&path, prompt, total)?;
            } else if path
                .file_name()
                .is_some_and(|name| name == ".echo-acp-attempts")
            {
                let contents = fs::read_to_string(&path)
                    .with_context(|| format!("reading fixture attempts from {}", path.display()))?;
                let attempts: serde_json::Value = serde_json::from_str(&contents)?;
                *total += attempts
                    .get(prompt)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
            }
        }
        Ok(())
    }

    let mut total = 0;
    read(daemon.root.path(), prompt, &mut total)?;
    Ok(total)
}

async fn wait_failed(
    client: &TestClient,
    thread: ThreadId,
    run: RunId,
) -> Result<(viz_client::protocol::Run, RunEnd)> {
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(run),
            timeout_ms: Some(10_000),
        })
        .await?;
    let settled = outcome.run.context("the run disappeared")?;
    let RunState::Failed { error } = &settled.state else {
        bail!("run did not fail: {:?}", settled.state);
    };
    let end = latest_run_end(client, thread).await?;
    ensure!(
        settled.failure == end.failure && error == &end.error,
        "the failed run and its end entry disagree: {settled:?} vs {end:?}"
    );
    Ok((settled, end))
}

async fn latest_run_end(client: &TestClient, thread: ThreadId) -> Result<RunEnd> {
    let page = client
        .request(&ListEntries {
            thread,
            anchor: EntryAnchor::Latest,
            limit: Some(50),
        })
        .await?;
    page.entries
        .into_iter()
        .filter_map(|entry| match entry.data {
            EntryData::Run(end) => Some(end),
            EntryData::Prompt { .. }
            | EntryData::Transcript(_)
            | EntryData::ToolUpdate { .. }
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => None,
        })
        .next_back()
        .context("the thread has no run end entry")
}

/// The first newline-delimited hello is the whole handshake: the server
/// describes itself, and refuses before any session a client that speaks
/// another protocol, names an unknown environment, or is a peer asking to be
/// proxied.
#[tokio::test]
async fn the_hello_is_the_handshake() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint.clone()).await?;
        let hello = client.hello();
        ensure!(
            hello.environment == "smoke" && hello.protocol == PROTOCOL_VERSION,
            "unexpected identity {hello:?}"
        );

        let Err(unknown) = TestClient::connect(&endpoint, Some("nowhere")).await else {
            bail!("an unknown environment was accepted");
        };
        let unknown = unknown
            .downcast::<Error>()
            .expect("the refusal must be a viz client error");
        ensure!(
            matches!(
                &unknown,
                Error::Environment { expected, actual }
                    if expected == "nowhere" && actual == "smoke" && unknown.is_permanent()
            ),
            "an unknown environment was not refused: {unknown:?}"
        );

        let peer = PeerIdentity {
            source: "laptop",
            delegation: true,
        };
        let proxied = Client::connect_peer(&endpoint, "elsewhere", peer).await;
        ensure!(
            matches!(&proxied, Err(Error::Environment { expected, actual }) if expected == "elsewhere" && actual == "smoke"),
            "a peer was proxied: {proxied:?}"
        );

        // The server keeps bytes read alongside the hello: the first call
        // arrives in the same write and must not be dropped with the buffer.
        let mut stream = tokio::net::UnixStream::connect(&daemon.socket).await?;
        let hello_req = encode(&RequestFrame::new(
            1,
            HELLO,
            &HelloRequest {
                protocol: PROTOCOL_VERSION,
                environment: None,
                caller: Caller::Operator,
            },
        )?)?;
        let list_req = encode(&RequestFrame::new(
            2,
            ListEnvironments::NAME,
            &ListEnvironments {},
        )?)?;
        let mut pipelined = pack_frame(&hello_req);
        pipelined.extend_from_slice(&pack_frame(&list_req));
        stream.write_all(&pipelined).await?;
        let hello_frame = read_raw_frame(&mut stream)
            .await?
            .context("missing hello reply")?;
        let list_frame = read_raw_frame(&mut stream)
            .await?
            .context("missing list reply")?;
        let ServerFrame::Response(hello_resp) = decode::<ServerFrame>(&hello_frame)? else {
            bail!("expected hello response");
        };
        let hello: Hello = decode(&hello_resp.result.expect("hello ok").0)?;
        let ServerFrame::Response(list_resp) = decode::<ServerFrame>(&list_frame)? else {
            bail!("expected list response");
        };
        let env_list: EnvironmentList = decode(&list_resp.result.expect("list ok").0)?;
        ensure!(
            hello.environment == "smoke" && !env_list.environments.is_empty(),
            "pipelined bytes were lost: {hello:?} {env_list:?}"
        );

        // Reject both older and newer wire versions before any session.
        for version in [PROTOCOL_VERSION + 1, PROTOCOL_VERSION - 1] {
            let mut stream = tokio::net::UnixStream::connect(&daemon.socket).await?;
            let req = encode(&RequestFrame::new(
                1,
                HELLO,
                &HelloRequest {
                    protocol: version,
                    environment: None,
                    caller: Caller::Operator,
                },
            )?)?;
            write_raw_frame(&mut stream, &req).await?;
            let frame = read_raw_frame(&mut stream)
                .await?
                .context("missing protocol refusal")?;
            let ServerFrame::Response(response) = decode::<ServerFrame>(&frame)? else {
                bail!("expected response frame");
            };
            let error = response.result.expect_err("wrong version accepted");
            ensure!(
                error.code == ErrorCode::INVALID_PARAMS
                    && error.data
                        == Some(RpcErrorData::Hello(HelloError::Protocol {
                            server: PROTOCOL_VERSION,
                        })),
                "protocol {version} was not refused at the hello: {error:?}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("handshake test timed out")?
}

/// Every database mints one environment id: a restarted daemon reports the
/// same id, and a fresh database reports a different one.
#[tokio::test]
async fn environment_id_survives_restart_and_is_unique_per_database() -> Result<()> {
    let result = time::timeout(Duration::from_secs(30), async {
        let daemon = Daemon::new()?;
        let endpoint = daemon.endpoint();
        let mut server = daemon.spawn()?;
        let first = connect(&mut server, &endpoint)
            .await?
            .hello()
            .environment_id;
        stop(&mut server).await?;

        let mut server = daemon.spawn()?;
        let restarted = connect(&mut server, &endpoint)
            .await?
            .hello()
            .environment_id;
        stop(&mut server).await?;
        ensure!(
            restarted == first,
            "the restarted daemon changed its environment id from {first} to {restarted}"
        );

        let fresh = Daemon::new()?;
        let fresh_endpoint = fresh.endpoint();
        let mut server = fresh.spawn()?;
        let other = connect(&mut server, &fresh_endpoint)
            .await?
            .hello()
            .environment_id;
        stop(&mut server).await?;
        ensure!(
            other != first,
            "a fresh database reused the environment id {first}"
        );
        Ok(())
    })
    .await;
    result.context("environment id test timed out")?
}

/// A reply whose header cannot be parsed closes the connection, so its caller
/// gets an error instead of waiting forever.
#[tokio::test]
async fn an_unreadable_reply_fails_the_call() -> Result<()> {
    let root = tempfile::tempdir()?;
    let socket = root.path().join("malformed.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let _hello = read_raw_frame(&mut stream).await?;
        let reply = encode(&ServerFrame::<()>::Response(ResponseFrame {
            id: 0,
            result: Ok(WireBytes(encode(&Hello {
                protocol: PROTOCOL_VERSION,
                version: "test".into(),
                environment: "fake".into(),
                environment_id: EnvironmentId::from_u128(1),
                host: HostId::try_from("00000000-0000-0000-0000-000000000000".to_owned())?,
                harnesses: Vec::new(),
                bots: Vec::new(),
            })?)),
        }))?;
        write_raw_frame(&mut stream, &reply).await?;
        let _call = read_raw_frame(&mut stream).await?;
        write_raw_frame(&mut stream, &[0xff, 0xff, 0xff]).await?;
        Ok::<_, anyhow::Error>(())
    });
    let endpoint = Endpoint::Unix(viz_config::SocketPath::new(socket)?);
    let connection = Client::connect(&endpoint, None).await?;
    let result = time::timeout(
        Duration::from_secs(5),
        connection.client.request(&ListEnvironments {}),
    )
    .await
    .context("a malformed reply left the call pending")?;
    ensure!(
        matches!(&result, Err(Error::Closed(reason)) if reason.contains("unreadable")),
        "unexpected result for a malformed reply: {result:?}"
    );
    server.await??;
    Ok(())
}

/// A half-close after pipelined requests still drains the replies.
#[tokio::test]
async fn a_half_closed_connection_drains_its_replies() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        drop(connect(&mut server, &daemon.endpoint()).await?);
        let mut stream = tokio::net::UnixStream::connect(&daemon.socket).await?;
        let hello_req = encode(&RequestFrame::new(
            1,
            HELLO,
            &HelloRequest {
                protocol: PROTOCOL_VERSION,
                environment: None,
                caller: Caller::Operator,
            },
        )?)?;
        let list_req = encode(&RequestFrame::new(
            2,
            ListEnvironments::NAME,
            &ListEnvironments {},
        )?)?;
        let mut requests = pack_frame(&hello_req);
        requests.extend_from_slice(&pack_frame(&list_req));
        stream.write_all(&requests).await?;
        stream.shutdown().await?;
        let hello_frame = read_raw_frame(&mut stream)
            .await?
            .context("half-closed connection dropped hello reply")?;
        let list_frame = read_raw_frame(&mut stream)
            .await?
            .context("half-closed connection dropped list reply")?;
        let ServerFrame::Response(hello_resp) = decode::<ServerFrame>(&hello_frame)? else {
            bail!("expected hello response");
        };
        let hello: Hello = decode(&hello_resp.result.expect("hello ok").0)?;
        let ServerFrame::Response(list_resp) = decode::<ServerFrame>(&list_frame)? else {
            bail!("expected list response");
        };
        let env_list: EnvironmentList = decode(&list_resp.result.expect("list ok").0)?;
        ensure!(
            hello.environment == "smoke" && !env_list.environments.is_empty(),
            "a half-closed connection dropped a reply: {hello:?} {env_list:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("half-closed connection test timed out")?
}

/// A whole blob upload and a download can overlap ordinary RPCs.
async fn transfer_attachment(driver: &TestClient, thread: ThreadId) -> Result<()> {
    let client = driver.requests();
    let list = ListThreads::default();
    let bytes = b"attachment data\n".repeat(40_000);
    let (blob, _) = tokio::try_join!(
        viz_client::content::put_blob(&client, "fixture.txt", "text/plain", &bytes),
        driver.request(&list),
    )?;
    let digest = blob.reference.blob;
    let mut prompt = Prompt::new("with attachment");
    prompt.append_reference(
        "fixture.txt",
        PromptRef::Attachment {
            id: digest.clone(),
            name: "fixture.txt".into(),
            mime: "text/plain".into(),
        },
    );
    let sent = driver
        .request(&SendInput {
            thread,
            prompt: Some(prompt),
            request_id: None,
        })
        .await?;
    let (download, _) = tokio::try_join!(
        viz_client::content::read_blob(&client, &digest, bytes.len()),
        driver.request(&list),
    )?;
    ensure!(download.bytes == bytes, "the attachment changed in transit");
    let settled = driver
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(
        settled
            .run
            .is_some_and(|run| run.state.status().is_settled()),
        "the attachment prompt did not settle"
    );
    Ok(())
}

/// Saving a file over the transfer cap reports the cap instead of sending the
/// value.
#[tokio::test]
async fn saving_an_oversized_file_reports_the_limit() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let driver = connect(&mut server, &daemon.endpoint()).await?;
        let path = daemon.root.path().join("too-large.bin");
        fs::File::create(&path)?.set_len((limits::ATTACHMENT_TOTAL_BYTES + 1) as u64)?;
        let path = path.to_str().context("non-UTF-8 fixture path")?;
        let client = driver.requests();
        let error = viz_client::content::download_file(&client, None, path, &mut tokio::io::sink())
            .await
            .expect_err("an oversized file was saved");
        ensure!(
            error
                .to_string()
                .contains("file too large to transfer (21 MiB > 20 MiB)"),
            "unexpected save error: {error}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("oversized file test timed out")?
}

/// A blob uploaded with `blob.put` survives daemon restart, can be referenced
/// in a prompt, and reads back identically via `blob.read`.
#[tokio::test]
async fn a_put_blob_round_trips_through_a_prompt_across_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let bytes = b"uploaded before restart";
        let requests = driver.requests();
        let blob =
            viz_client::content::put_blob(&requests, "note.txt", "text/plain", bytes).await?;
        drop(driver);
        stop(&mut server).await?;
        server = daemon.spawn()?;

        let driver = connect(&mut server, &endpoint).await?;
        let digest = blob.reference.blob;
        let mut prompt = Prompt::new("read this");
        prompt.append_reference(
            "note.txt",
            PromptRef::Attachment {
                id: digest.clone(),
                name: blob.reference.name,
                mime: blob.reference.mime,
            },
        );
        let launched = driver
            .request(&LaunchThread {
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("launch did not create a run")?;
        let answer = wait_answer(&driver, launched.thread, run).await?;
        ensure!(
            answer.contains("read this"),
            "unexpected answer: {answer:?}"
        );
        let requests = driver.requests();
        let download = viz_client::content::read_blob(&requests, &digest, bytes.len()).await?;
        ensure!(download.bytes == bytes);
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("put-blob round-trip test timed out")?
}

/// Mark-and-sweep GC deletes unreferenced blobs (and disk-only orphans) older
/// than one hour, while preserving referenced blobs of any age.
#[tokio::test]
async fn reconcile_gc_sweeps_old_unreferenced_blobs_and_keeps_referenced_ones() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();

        let kept_bytes = b"referenced attachment bytes";
        let kept =
            viz_client::content::put_blob(&requests, "kept.txt", "text/plain", kept_bytes).await?;
        let orphan_bytes = b"unreferenced orphan bytes";
        let orphan =
            viz_client::content::put_blob(&requests, "orphan.txt", "text/plain", orphan_bytes)
                .await?;

        let mut prompt = Prompt::new("keep this attachment");
        prompt.append_reference(
            "kept.txt",
            PromptRef::Attachment {
                id: kept.reference.blob.clone(),
                name: kept.reference.name.clone(),
                mime: kept.reference.mime.clone(),
            },
        );
        let launched = driver
            .request(&LaunchThread {
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("launch did not create a run")?;
        wait_answer(&driver, launched.thread, run).await?;

        let blobs_root = daemon.database.with_file_name("blobs").join("sha256");
        let kept_id = kept.reference.blob.as_str();
        let orphan_id = orphan.reference.blob.as_str();
        let kept_path = blobs_root.join(&kept_id[..2]).join(kept_id);
        let orphan_path = blobs_root.join(&orphan_id[..2]).join(orphan_id);
        let disk_only_id = "0".repeat(64);
        let disk_only_dir = blobs_root.join("00");
        let disk_only_path = disk_only_dir.join(&disk_only_id);

        drop(driver);
        stop(&mut server).await?;

        // Age both committed blobs and a disk-only orphan past the 1h GC
        // window.
        let two_hours_ago = SystemTime::now() - Duration::from_hours(2);
        fs::create_dir_all(&disk_only_dir)?;
        fs::write(&disk_only_path, b"disk only orphan")?;
        for path in [&kept_path, &orphan_path, &disk_only_path] {
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_modified(two_hours_ago)?;
        }
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            let old_ms = 1_i64;
            sqlx::query("UPDATE blobs SET created_at = ?1")
                .bind(old_ms)
                .execute(&mut db)
                .await?;
        }

        // Restart triggers startup reconciliation (mark-and-sweep GC).
        server = daemon.spawn()?;
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();

        ensure!(
            !orphan_path.exists(),
            "old unreferenced blob file survived GC"
        );
        ensure!(
            !disk_only_path.exists(),
            "old disk-only orphan blob file survived GC"
        );
        ensure!(kept_path.exists(), "referenced blob file was swept by GC");

        let read_orphan =
            viz_client::content::read_blob(&requests, &orphan.reference.blob, orphan_bytes.len())
                .await;
        ensure!(
            matches!(
                read_orphan,
                Err(Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                })
            ),
            "swept blob was still readable: {read_orphan:?}"
        );

        let read_kept =
            viz_client::content::read_blob(&requests, &kept.reference.blob, kept_bytes.len())
                .await?;
        ensure!(
            read_kept.bytes == kept_bytes,
            "referenced blob bytes changed"
        );

        // Re-uploading the previously swept digest works cleanly.
        let reuploaded =
            viz_client::content::put_blob(&requests, "orphan.txt", "text/plain", orphan_bytes)
                .await?;
        ensure!(reuploaded == orphan, "re-uploading swept digest failed");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("blob mark-and-sweep GC test timed out")?
}

/// Deleting a thread cascades its entries, runs, and drafts, releasing every
/// blob reference they held so GC collects their blobs once old enough.
#[tokio::test]
async fn deleting_a_thread_releases_its_blobs_for_collection() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftWritten, SaveDraft, ThreadDeleted};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();

        let prompt_bytes = b"referenced by the launched prompt";
        let prompt_blob =
            viz_client::content::put_blob(&requests, "prompt.txt", "text/plain", prompt_bytes)
                .await?;
        let draft_bytes = b"referenced by the thread's draft";
        let draft_blob =
            viz_client::content::put_blob(&requests, "draft.txt", "text/plain", draft_bytes)
                .await?;

        let mut prompt = Prompt::new("keep this attachment");
        prompt.append_reference(
            "prompt.txt",
            PromptRef::Attachment {
                id: prompt_blob.reference.blob.clone(),
                name: prompt_blob.reference.name.clone(),
                mime: prompt_blob.reference.mime.clone(),
            },
        );
        let launched = driver
            .request(&LaunchThread {
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("launch did not create a run")?;
        wait_answer(&driver, launched.thread, run).await?;

        let mut draft_prompt = Prompt::new("draft");
        draft_prompt.append_reference(
            "draft.txt",
            PromptRef::Attachment {
                id: draft_blob.reference.blob.clone(),
                name: draft_blob.reference.name.clone(),
                mime: draft_blob.reference.mime.clone(),
            },
        );
        let written = driver
            .request(&SaveDraft {
                draft: Draft {
                    id: DraftId::for_thread(launched.thread),
                    prompt: draft_prompt,
                    updated_at: 1,
                },
                expected_revision: None,
            })
            .await?;
        ensure!(
            matches!(written, DraftWritten::Saved { .. }),
            "the thread draft was not saved: {written:?}"
        );

        let deleted = driver
            .request(&DeleteThread {
                thread: launched.thread,
                remove_worktree: false,
            })
            .await?;
        ensure!(
            deleted == ThreadDeleted::Kept,
            "unexpected deletion: {deleted:?}"
        );

        drop(driver);
        stop(&mut server).await?;

        let blobs_root = daemon.database.with_file_name("blobs").join("sha256");
        let two_hours_ago = SystemTime::now() - Duration::from_hours(2);
        for blob in [&prompt_blob.reference.blob, &draft_blob.reference.blob] {
            let id = blob.as_str();
            let path = blobs_root.join(&id[..2]).join(id);
            ensure!(
                path.exists(),
                "the blob was missing before GC: {}",
                path.display()
            );
            fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_modified(two_hours_ago)?;
        }
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            let refs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blob_refs")
                .fetch_one(&mut db)
                .await?;
            ensure!(
                refs == 0,
                "deleting the thread left {refs} blob references behind"
            );
            sqlx::query("UPDATE blobs SET created_at = 1")
                .execute(&mut db)
                .await?;
        }

        server = daemon.spawn()?;
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();
        for blob in [&prompt_blob.reference.blob, &draft_blob.reference.blob] {
            let id = blob.as_str();
            let path = blobs_root.join(&id[..2]).join(id);
            let read = viz_client::content::read_blob(&requests, blob, 1024).await;
            ensure!(
                matches!(
                    read,
                    Err(Error::Rpc {
                        code: ErrorCode::NOT_FOUND,
                        ..
                    })
                ),
                "a blob whose thread was deleted remained readable: {read:?}"
            );
            ensure!(
                !path.exists(),
                "GC left the deleted thread's blob file behind: {}",
                path.display()
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("deleted-thread blob GC test timed out")?
}

/// Editors show a pill's sigil; the wire and the harness see only its name.
/// A file arrives as a link labeled by its name and a model as a `viz://model`
/// URI.
async fn pills_reach_the_harness_by_name(client: &TestClient, thread: ThreadId) -> Result<()> {
    use viz_client::draft::{DraftData, DraftPill, PillRef, encode};

    let text = "check @main.rs with ^opus";
    let pill = |label: &str, target| {
        let start = text.find(label).expect("label in text");
        DraftPill {
            range: start..start + label.len(),
            reference: PillRef::new(target),
        }
    };
    let prompt = encode(&DraftData {
        text: text.into(),
        pills: vec![
            pill(
                "@main.rs",
                PromptRef::File {
                    path: "main.rs".into(),
                    directory: false,
                },
            ),
            pill(
                "^opus",
                PromptRef::Model {
                    harness: Some("echo".into()),
                    model: "opus".into(),
                    thinking: None,
                },
            ),
        ],
        ..DraftData::default()
    });
    ensure!(
        prompt.display_text() == "check main.rs with opus",
        "a stored label kept its sigil: {:?}",
        prompt.text
    );
    let sent = client
        .request(&SendInput {
            thread,
            prompt: Some(prompt),
            request_id: None,
        })
        .await?;
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    let Some(RunState::Completed {
        answer: Some(answer),
    }) = outcome.run.map(|run| run.state)
    else {
        bail!("the pill prompt did not complete");
    };
    ensure!(
        answer.starts_with("echo: check [main.rs](<file://")
            && answer.ends_with(" with [opus](<viz://model/echo/opus>)"),
        "the harness saw {answer:?}"
    );
    Ok(())
}

async fn authentication_failure_is_recorded(client: &TestClient, thread: ThreadId) -> Result<()> {
    let run = send(client, thread, "auth-required").await?;
    let result = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(matches!(
        result.run.map(|run| run.state),
        Some(RunState::Failed { .. })
    ));
    let latest = client
        .request(&ListEntries {
            thread,
            anchor: EntryAnchor::Latest,
            limit: Some(8),
        })
        .await?;
    ensure!(
        latest.entries.iter().any(|entry| {
            matches!(&entry.data, EntryData::Run(end) if end
                .failure
                .as_ref()
                .is_some_and(|failure| failure.reason == RunFailureReason::Auth
                    && failure.certainty == RunFailureCertainty::PossiblyExecuted))
        }),
        "the ACP auth code did not reach the persisted transcript"
    );
    Ok(())
}

/// A harness learns its thread from its system prompt and gets its viz tools
/// as an MCP server, not through its environment, over ACP when it can and
/// otherwise as a subprocess. Delegating twice through those tools with one
/// key makes one task, whose result the parent reads by waiting; nothing is
/// pushed into the parent's conversation.
#[tokio::test]
async fn delegation_through_the_tools_is_read_not_pushed() -> Result<()> {
    for transport in ["stdio", "acp"] {
        let secrets = tempfile::tempdir()?;
        let harness = env_secret_file(secrets.path(), "ECHO_ACP_MCP", transport)?;
        delegate_through_the_tools(&Daemon::configured("local", "", &harness)?)
            .await
            .with_context(|| format!("with the tools over {transport}"))?;
    }
    Ok(())
}

async fn delegate_through_the_tools(daemon: &Daemon) -> Result<()> {
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let run = send(&client, parent, "context").await?;
        let context = wait_answer(&client, parent, run).await?;
        ensure!(
            context == format!("echo: thread={parent} told=True inherited=False"),
            "the harness was not told where it runs: {context:?}"
        );
        let tools = complete(&client, parent, "mcp tools").await?;
        ensure!(
            tools
                == "echo: agent_answer agent_cancel agent_list agent_question agent_send \
                    agent_show agent_spawn agent_wait environments_list",
            "the harness discovered other tools: {tools:?}"
        );
        let run = send(&client, parent, "delegate").await?;
        wait_answer(&client, parent, run).await?;
        let listed = tool(&client, parent, "agent_list", json!({})).await?;
        let [task] = listed["children"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        else {
            bail!("expected one task: {listed}");
        };
        let task = task["id"].as_str().context("listed task has no id")?;
        let waited = tool(&client, parent, "agent_wait", json!({ "thread": task })).await?;
        ensure!(
            waited["task"]["result"] == "echo: fixture child",
            "waiting did not return the child's answer: {waited}"
        );
        let entries = client
            .request(&ListEntries {
                thread: parent,
                anchor: EntryAnchor::Latest,
                limit: Some(50),
            })
            .await?
            .entries;
        ensure!(
            !entries
                .iter()
                .any(|entry| matches!(entry.data, EntryData::TaskResult { .. })),
            "something was pushed into the parent: {entries:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("delegation test timed out")?
}

/// A thread's binding lapses with the server that minted it: after a
/// restart `viz mcp` refuses it, and the thread's reopened session is
/// declared a fresh binding whose tools answer.
#[tokio::test]
async fn a_binding_lapses_with_its_server() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let minted = complete(&client, thread, "binding").await?;
        let minted = minted.strip_prefix("echo: ").unwrap_or(&minted).to_owned();
        drop(client);
        stop(&mut server).await?;
        server = daemon.spawn()?;

        let client = connect(&mut server, &endpoint).await?;
        // The echo harness cannot load its old session, so the reopened one's
        // first prompt carries the thread's history.
        complete(&client, thread, "reopen").await?;
        let fresh = complete(&client, thread, "binding").await?;
        let fresh = fresh.strip_prefix("echo: ").unwrap_or(&fresh).to_owned();
        ensure!(fresh != minted, "the restarted server reused the binding");
        let (status, _, refusal) = daemon.mcp(&minted).await?;
        ensure!(
            !status.success() && refusal.contains("invalid thread binding"),
            "viz mcp accepted a binding from before the restart: {status} {refusal}"
        );
        let (status, reply, report) = daemon.mcp(&fresh).await?;
        let reply: serde_json::Value = serde_json::from_str(&reply).with_context(|| {
            format!("viz mcp did not answer the fresh binding: {status} {report}")
        })?;
        ensure!(
            reply["result"]["isError"] == false,
            "the fresh binding's tools failed: {reply}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("binding rotation test timed out")?
}

/// A harness that cancels its wait on a subagent that keeps running gets the
/// wait back at once, as cancelled over ACP and unanswered over stdio, as
/// MCP has it. Its tools keep answering on the same connection, and its turn
/// finishes normally.
#[tokio::test]
async fn a_cancelled_wait_ends_at_once_and_leaves_the_tools_answering() -> Result<()> {
    for (transport, wait) in [("acp", "error -32800"), ("stdio", "unanswered")] {
        let secrets = tempfile::tempdir()?;
        let harness = env_secret_file(secrets.path(), "ECHO_ACP_MCP", transport)?;
        cancel_a_wait(&Daemon::configured("local", "", &harness)?, wait)
            .await
            .with_context(|| format!("with the tools over {transport}"))?;
    }
    Ok(())
}

async fn cancel_a_wait(daemon: &Daemon, wait: &str) -> Result<()> {
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let child = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        wait_file(&release.with_extension("started")).await?;
        // Uncancelled, the wait would outlast the ten seconds the turn gets.
        let answer = complete(&client, parent, &format!("mcp-cancel-wait {child}")).await?;
        let listed = answer
            .strip_prefix(&format!("echo: wait={wait} list="))
            .with_context(|| format!("the wait did not end as cancelled: {answer}"))?;
        let listed: serde_json::Value = serde_json::from_str(listed)
            .with_context(|| format!("the tools stopped answering: {answer}"))?;
        ensure!(
            listed["children"][0]["id"] == child.to_string()
                && listed["children"][0]["status"] == "running",
            "the listing after the cancelled wait is wrong: {listed}"
        );
        fs::write(&release, "")?;
        let task = wait_task(&client, parent, child).await?;
        ensure!(task["status"] == "completed", "{task}");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("cancelled wait test timed out")?
}

/// Edits and reverts survive removal of a declaration and reactivation.
#[tokio::test]
async fn a_bots_history_is_its_undo() -> Result<()> {
    let daemon = Daemon::new()?;
    let original = fs::read_to_string(&daemon.config)?;
    daemon.declare("[bots.reviewer]\nname = \"Reviewer\"")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "reviewer"])
            .await?;
        ensure!(
            created["definition"]["valid"]["name"] == "Reviewer",
            "the new bot has no name: {created}"
        );
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let starter = fs::read_to_string(repo.join("SOUL.md"))?;
        fs::write(repo.join("SOUL.md"), "You are terse.\n")?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        let summaries: Vec<_> = history
            .as_array()
            .context("history is not a list")?
            .iter()
            .map(|commit| commit["summary"].as_str().unwrap_or_default())
            .collect();
        ensure!(
            summaries == ["Save edits", "Create Reviewer"],
            "the edit is not in the history: {history}"
        );
        let edit = history[0]["revision"].as_str().context("no revision")?;
        daemon.cli(&["bot", "revert", "reviewer", edit]).await?;
        ensure!(
            fs::read_to_string(repo.join("SOUL.md"))? == starter,
            "reverting the edit did not restore the file"
        );
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(
            history.as_array().map(Vec::len) == Some(3),
            "the revert is not a commit of its own: {history}"
        );

        stop(&mut server).await?;
        fs::write(&daemon.config, original)?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &daemon.endpoint()).await?;
        ensure!(
            client
                .hello()
                .bots
                .iter()
                .any(|bot| bot.handle.as_str() == "reviewer" && !bot.declared),
            "hello did not describe the retained undeclared bot: {:?}",
            client.hello().bots
        );
        let (_, listed) = daemon.cli_json(&["bot", "list", "--json"]).await?;
        ensure!(listed[0]["definition"] == "undeclared", "{listed}");
        ensure!(
            !daemon
                .cli_status(&["bot", "home", "reviewer"])
                .await?
                .status
                .success()
        );
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == starter);
        stop(&mut server).await?;
        daemon.declare("[bots.reviewer]")?;
        server = daemon.spawn()?;
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, restored) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(history == restored);
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("bot history test timed out")?
}

/// Oversized bot display names fail server startup with a clear configuration
/// error rather than blowing the `Hello` frame budget.
#[tokio::test]
async fn an_oversized_bot_name_fails_startup() -> Result<()> {
    let daemon = Daemon::new()?;
    let long_name = "a".repeat(300);
    daemon.declare(&format!("[bots.keeper]\nname = \"{long_name}\""))?;
    let output = daemon.command()?.output().await?;
    ensure!(
        !output.status.success(),
        "server unexpectedly accepted an oversized bot display name"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        stderr.contains("display name") && stderr.contains("limit"),
        "expected bot display name limit error, got: {stderr}"
    );
    Ok(())
}

/// A bot's home thread is made the first time it is asked for, once, in the
/// bot's repository. Its session is told the bot's files and its owner's
/// profile once, then only what changed. What a run changes in the bot's
/// files is committed under the run's ID by the time the run is seen to end.
#[tokio::test]
async fn a_bot_home_keeps_and_is_told_its_files() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let log = logs.path().join("prompts");
    let harness = env_secret_file(
        logs.path(),
        "ECHO_ACP_PROMPT_LOG",
        log.to_str().context("the prompt log path is UTF-8")?,
    )?;
    let mut daemon = Daemon::configured("local", "", &harness)?;
    let store = daemon.root.path().join("store");
    let config = daemon.root.path().join("config");
    fs::create_dir(&store)?;
    fs::create_dir(&config)?;
    fs::create_dir(store.join("avatars"))?;
    fs::create_dir(store.join("bots"))?;
    fs::write(store.join("avatars/keeper.png"), [1, 2, 3])?;
    fs::write(store.join("bots/base.md"), "Respect deadlines.")?;
    fs::write(store.join("USER.md"), "Prefers brevity.")?;
    daemon.declare(
        r#"[bots.keeper]
avatar = "keeper.png"
instructions = { file = "base.md" }"#,
    )?;
    fs::rename(&daemon.config, store.join("config.toml"))?;
    daemon.config = config.join("config.toml");
    for name in ["config.toml", "USER.md", "avatars", "bots"] {
        std::os::unix::fs::symlink(store.join(name), config.join(name))?;
    }
    for name in [
        "config.toml",
        "USER.md",
        "avatars/keeper.png",
        "bots/base.md",
    ] {
        fs::set_permissions(store.join(name), fs::Permissions::from_mode(0o444))?;
    }
    for dir in [&config, &store, &store.join("avatars"), &store.join("bots")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555))?;
    }
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        ensure!(repo == daemon.database.with_file_name("bots/keeper"));
        ensure!(created["definition"]["valid"]["avatar"] == serde_json::json!([1, 2, 3]));
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let (_, again) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        ensure!(home == again, "a second home was made: {home} then {again}");
        let home = home["thread"].as_str().context("no home thread")?;
        let turn = async |text: &str| -> Result<String> {
            let (_, sent) = daemon
                .cli_json(&["thread", "send", "--json", home, text])
                .await?;
            let run = sent["run"].as_str().context("no run")?.to_owned();
            daemon.cli(&["thread", "wait", home, "--run", &run]).await?;
            Ok(run)
        };

        turn("hello").await?;
        turn("again").await?;
        let run = turn("remember likes tea").await?;
        ensure!(
            fs::read_to_string(repo.join("MEMORY.md"))?.ends_with("likes tea\n"),
            "the run did not write in the bot's repository"
        );
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        ensure!(
            history[0]["summary"] == format!("Run {run}"),
            "the run's edit is not its own commit: {history}"
        );
        turn("later").await?;

        let prompts: Vec<String> = fs::read_to_string(&log)?
            .lines()
            .map(|line| {
                let logged: serde_json::Value = serde_json::from_str(line)?;
                Ok(logged["prompt"].as_str().unwrap_or_default().to_owned())
            })
            .collect::<Result<_>>()?;
        let [first, second, third, fourth] = prompts.as_slice() else {
            bail!("expected four prompts: {prompts:?}");
        };
        // Each message is named for the bot's tools, after anything it is
        // told of its files.
        let introduced = |prompt: &str, text: &str| {
            prompt
                .rsplit_once("The message below is [m")
                .and_then(|(_, rest)| rest.split_once("], from your owner in viz.\n\n"))
                .is_some_and(|(seq, rest)| seq.parse::<u64>().is_ok() && rest == text)
        };
        ensure!(
            [
                "## SOUL.md",
                "Respect deadlines.",
                "Prefers brevity.",
                "## MEMORY.md"
            ]
            .iter()
            .all(|part| first.contains(part))
                && introduced(first, "hello"),
            "the first prompt was not told the bot's files: {first:?}"
        );
        ensure!(
            second.starts_with("The message below")
                && introduced(second, "again")
                && third.starts_with("The message below")
                && introduced(third, "remember likes tea"),
            "an unchanged bot was told its files again: {second:?}, {third:?}"
        );
        ensure!(
            fourth.contains("## MEMORY.md")
                && fourth.contains("likes tea")
                && !fourth.contains("## SOUL.md")
                && introduced(fourth, "later"),
            "the prompt after an edit was not told only what changed: {fourth:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    for dir in [&config, &store, &store.join("avatars"), &store.join("bots")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    }
    result.context("bot home test timed out")?
}

/// A bot's reminder is its own: only its home's agent can set one. It fires
/// once into the home as a prompt sent by the reminder, unless a cancel
/// commits first, and one that came due while the server was down fires
/// when it is back.
#[tokio::test]
async fn a_bots_reminder_fires_once_in_its_home_unless_cancelled_first() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let log = logs.path().join("prompts");
    let harness = env_secret_file(
        logs.path(),
        "ECHO_ACP_PROMPT_LOG",
        log.to_str().context("the prompt log path is UTF-8")?,
    )?;
    let daemon = Daemon::configured("local", "", &harness)?;
    let endpoint = daemon.endpoint();
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let soon = |millis: i64| -> String {
        (jiff::Timestamp::now() + jiff::SignedDuration::from_millis(millis)).to_string()
    };
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;

        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        // The home's first prompt carries the bot's files; later ones are
        // the fixture's commands alone.
        complete(&client, home, "hello").await?;

        let plain = client.request(&LaunchThread::default()).await?.thread;
        let arguments = json!({ "at": soon(0), "text": "nothing" });
        let refused = complete(&client, plain, &format!("mcp remind {arguments}")).await?;
        ensure!(
            refused.contains("unknown tool"),
            "a thread that is no bot's home set a reminder: {refused:?}"
        );

        let tea = tool(
            &client,
            home,
            "remind",
            json!({ "at": soon(5_500), "text": "tea" }),
        )
        .await?;
        // Walk falls due before tea, so tea firing proves a cancelled walk
        // never fires. Both are seconds away so the cancel wins under load.
        let walk = tool(
            &client,
            home,
            "remind",
            json!({ "at": soon(5_000), "text": "walk" }),
        )
        .await?;
        let walk_id = walk["id"].as_str().context("no reminder id")?;
        let cancelled = tool(
            &client,
            home,
            "reminders_cancel",
            json!({ "reminder": walk_id }),
        )
        .await?;
        ensure!(
            cancelled["state"] == "cancelled",
            "the cancel did not win: {cancelled}"
        );

        let tea_id = tea["id"].as_str().context("no reminder id")?;
        let run = fired(&daemon, tea_id).await?;
        let run_id: RunId = run.parse()?;
        wait_answer(&client, home, run_id).await?;
        let entries = client
            .request(&ListEntries {
                thread: home,
                anchor: EntryAnchor::Latest,
                limit: Some(50),
            })
            .await?
            .entries;
        let reminded: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                if let EntryData::Prompt {
                    prompt,
                    cause: PromptCause::Reminder { reminder },
                } = &entry.data
                {
                    Some((reminder.to_string(), prompt.text.clone()))
                } else {
                    None
                }
            })
            .collect();
        ensure!(
            reminded == [(tea_id.to_owned(), "Your reminder is due: tea".to_owned())],
            "the home was not reminded once, by the reminder: {reminded:?}"
        );
        let cancelled = tool(
            &client,
            home,
            "reminders_cancel",
            json!({ "reminder": tea_id }),
        )
        .await?;
        ensure!(
            cancelled["state"]["fired"]["run"] == run.as_str(),
            "a cancel after firing changed the reminder: {cancelled}"
        );

        let stretch = tool(
            &client,
            home,
            "remind",
            json!({ "at": soon(1_000), "text": "stretch" }),
        )
        .await?;
        stop(&mut server).await?;
        time::sleep(Duration::from_millis(1_500)).await;
        server = daemon.spawn()?;
        connect(&mut server, &endpoint).await?;
        fired(&daemon, stretch["id"].as_str().context("no reminder id")?).await?;

        let (_, listed) = daemon
            .cli_json(&["bot", "reminders", "--json", "keeper"])
            .await?;
        let walk = listed
            .as_array()
            .and_then(|listed| listed.iter().find(|reminder| reminder["id"] == walk_id))
            .context("the cancelled reminder is not listed")?;
        ensure!(
            walk["state"] == "cancelled" && !fs::read_to_string(&log)?.contains("due: walk"),
            "a cancelled reminder fired: {walk}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("reminder test timed out")?
}

/// A malformed schedule is reported
/// and skipped, and a readable one fires into the bot's home, each
/// occurrence once. After downtime only the latest missed occurrence fires.
#[tokio::test]
async fn a_bots_schedule_fires_each_occurrence_once_and_only_the_latest_missed() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[[bots.clock.schedule]]
name = "tick"
cron = "* * * * * *"
tz = "UTC"
prompt = "tick"

[[bots.clock.schedule]]
name = "broken"
cron = "not a cron"
prompt = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        connect(&mut server, &endpoint).await?;
        let (_, shown) = daemon.cli_json(&["bot", "show", "--json", "clock"]).await?;
        let schedules = &shown["definition"]["valid"]["schedules"];
        ensure!(
            schedules[0]["timing"]["cron"]["cron"] == "* * * * * *"
                && schedules[1]["timing"]["invalid"]["error"].is_string(),
            "the schedules were not read as written: {shown}"
        );
        // The timer task reads schedules when it starts.
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon.cli_json(&["bot", "home", "--json", "clock"]).await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        while occurrences(&client, home).await?.len() < 2 {
            time::sleep(Duration::from_millis(100)).await;
        }

        let stopped = jiff::Timestamp::now();
        stop(&mut server).await?;
        time::sleep(Duration::from_secs(4)).await;
        let restarted = jiff::Timestamp::now();
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        // Wait until the schedule has caught up with the restart.
        let fired = loop {
            let fired = occurrences(&client, home).await?;
            if fired.iter().any(|instant| *instant >= restarted) {
                break fired;
            }
            time::sleep(Duration::from_millis(100)).await;
        };
        let distinct: std::collections::BTreeSet<_> = fired.iter().collect();
        ensure!(
            distinct.len() == fired.len(),
            "an occurrence fired twice: {fired:?}"
        );
        let missed = fired
            .iter()
            .filter(|instant| (stopped..restarted).contains(instant))
            .count();
        ensure!(
            missed <= 2,
            "{missed} occurrences of the downtime fired: {fired:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("schedule test timed out")?
}

/// The occurrences of schedule `tick` whose prompts started in `home`, in
/// order.
async fn occurrences(client: &TestClient, home: ThreadId) -> Result<Vec<jiff::Timestamp>> {
    let entries = client
        .request(&ListEntries {
            thread: home,
            anchor: EntryAnchor::Latest,
            limit: Some(200),
        })
        .await?
        .entries;
    Ok(entries
        .iter()
        .filter_map(|entry| match &entry.data {
            EntryData::Prompt {
                cause: PromptCause::Schedule { name, at },
                ..
            } if name == "tick" => Some(*at),
            EntryData::Prompt { .. }
            | EntryData::Transcript(_)
            | EntryData::ToolUpdate { .. }
            | EntryData::Run(_)
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => None,
        })
        .collect())
}

/// Waits until bot `keeper`'s `reminder` fires, and returns its run.
/// A dream works in a worktree of its bot and is merged back once, as one
/// commit of the bot's history, and its worktree is released. Each dream is
/// told what the home did since the last dream that was merged, not before.
#[tokio::test]
async fn a_bots_dream_merges_back_and_retells_only_what_is_new() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let log = logs.path().join("prompts");
    let harness = env_secret_file(
        logs.path(),
        "ECHO_ACP_PROMPT_LOG",
        log.to_str().context("the prompt log path is UTF-8")?,
    )?;
    let daemon = Daemon::configured("local", "", &harness)?;
    let endpoint = daemon.endpoint();
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        // The home's first prompt carries the bot's files; later ones are
        // the fixture's commands alone.
        complete(&client, home, "hello").await?;
        complete(&client, home, "remember first").await?;

        let first = dream(&daemon).await?;
        let state = settled_dream(&daemon, &first).await?;
        ensure!(
            state["integrated"]["revision"].is_string(),
            "the dream was not merged: {state}"
        );
        let memory = fs::read_to_string(repo.join("MEMORY.md"))?;
        ensure!(
            memory.contains("first") && memory.contains("dreamt"),
            "the dream's edit did not reach the bot: {memory:?}"
        );
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let merges = history
            .as_array()
            .context("history is not a list")?
            .iter()
            .filter(|commit| commit["summary"] == format!("Integrate dream {first}"))
            .count();
        ensure!(merges == 1, "the dream was not merged once: {history}");
        let worktree = repo
            .parent()
            .context("no bots directory")?
            .join(".dreams/keeper")
            .join(&first);
        ensure!(!worktree.exists(), "the merged dream's worktree remains");

        complete(&client, home, "remember second").await?;
        let second = dream(&daemon).await?;
        let state = settled_dream(&daemon, &second).await?;
        ensure!(
            state["integrated"]["revision"].is_string(),
            "the second dream was not merged: {state}"
        );
        let told: Vec<String> = fs::read_to_string(&log)?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .filter_map(|line| line.ok()?["prompt"].as_str().map(str::to_owned))
            .filter(|prompt| prompt.starts_with("You are dreaming"))
            .collect();
        ensure!(told.len() == 2, "{} dream prompts were sent", told.len());
        ensure!(
            told[0].contains("remember first"),
            "the first dream was not told the home's work: {:?}",
            told[0]
        );
        ensure!(
            told[1].contains("remember second") && !told[1].contains("remember first"),
            "the second dream was not told only what is new: {:?}",
            told[1]
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("dream merge test timed out")?
}

/// A bot dreams one dream at a time. A dream that conflicts with what the
/// bot changed while it dreamt leaves the bot's edit in place, keeps its own
/// work on its branch, and says so once in `DREAMS.md`.
#[tokio::test]
async fn a_conflicting_dream_keeps_both_sides_and_notes_it() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        complete(&client, home, "hello").await?;
        complete(&client, home, &format!("dream-hold {}", release.display())).await?;

        let held = dream(&daemon).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let again = daemon.cli_status(&["bot", "dream", "keeper"]).await?;
        ensure!(
            !again.status.success(),
            "a second dream started beside the first"
        );
        complete(&client, home, "remember mine").await?;
        fs::write(&release, "")?;

        let state = settled_dream(&daemon, &held).await?;
        let kept = state["conflicted"]["path"]
            .as_str()
            .with_context(|| format!("the dream did not conflict: {state}"))?;
        let memory = fs::read_to_string(repo.join("MEMORY.md"))?;
        ensure!(
            memory.contains("mine") && !memory.contains("dreamt"),
            "the bot's own edit did not win: {memory:?}"
        );
        let dreamt = fs::read_to_string(Path::new(kept).join("MEMORY.md"))?;
        ensure!(dreamt.contains("dreamt"), "the dream's work was not kept");
        let diary = fs::read_to_string(repo.join("DREAMS.md"))?;
        let marker = format!("<!-- viz:dream {held} -->");
        ensure!(
            diary.matches(&marker).count() == 1,
            "the conflict is not noted once: {diary:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("dream conflict test timed out")?
}

/// A bot dreams on its own: once its home has been idle long enough after
/// activity no dream was told of, and at each occurrence of its dream cron.
#[tokio::test]
async fn a_bot_dreams_after_untold_activity_and_on_its_cron() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[bots.keeper.dream]
after_idle = "1s"
[bots.sleeper.dream]
after_idle = "never"
cron = "* * * * * *"
tz = "UTC""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        settled_dreams(&daemon, "keeper", 1).await?;
        // New activity that a dream is told of before the home is idle long
        // enough needs no idle dream of its own.
        complete(&client, home, "remember again").await?;
        let told = dream(&daemon).await?;
        settled_dream(&daemon, &told).await?;
        // Long enough for either to dream again, were it to.
        time::sleep(Duration::from_secs(2)).await;
        let (_, listed) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            listed.as_array().map(Vec::len) == Some(2),
            "activity a dream was told of dreamt again: {listed}"
        );

        daemon.cli(&["bot", "home", "sleeper"]).await?;
        let scheduled = settled_dreams(&daemon, "sleeper", 2).await?;
        ensure!(
            scheduled
                .iter()
                .all(|state| state["integrated"].is_object()),
            "a scheduled dream was not merged: {scheduled:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("dream trigger test timed out")?
}

/// A bot whose home compacts its context dreams once of it, though it
/// never dreams on idle and has no dream cron.
#[tokio::test]
async fn a_bot_dreams_once_after_its_home_compacts() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        complete(&client, home, "compact").await?;
        settled_dreams(&daemon, "keeper", 1).await?;
        // Long enough for the timer to look again, were it to dream twice.
        time::sleep(Duration::from_secs(2)).await;
        let (_, listed) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            listed.as_array().map(Vec::len) == Some(1),
            "one compaction dreamt other than once: {listed}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("compaction dream test timed out")?
}

/// A harness switch opens a new home segment. Restarting the server
/// must not dream again for that segment.
#[tokio::test]
async fn a_bot_dreams_once_after_its_home_rotates() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        let (_, initial) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            initial.as_array().is_some_and(Vec::is_empty),
            "first segment triggered a dream: {initial}"
        );
        client
            .request(&ConfigureThread {
                thread: home,
                harness: Some("other".to_owned()),
                changes: Vec::new(),
            })
            .await?;
        settled_dreams(&daemon, "keeper", 1).await?;
        drop(client);
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let _client = connect(&mut server, &endpoint).await?;
        time::sleep(Duration::from_secs(2)).await;
        let (_, listed) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            listed.as_array().map(Vec::len) == Some(1),
            "one rotation dreamt other than once: {listed}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("rotation dream test timed out")?
}

/// The states of `bot`'s dreams once at least `count` have settled, oldest
/// first.
async fn settled_dreams(
    daemon: &Daemon,
    bot: &str,
    count: usize,
) -> Result<Vec<serde_json::Value>> {
    loop {
        let (_, listed) = daemon.cli_json(&["bot", "dreams", "--json", bot]).await?;
        let settled: Vec<_> = listed
            .as_array()
            .context("dreams are not a list")?
            .iter()
            .rev()
            .map(|dream| dream["state"].clone())
            .filter(|state| *state != "preparing" && state.get("dreaming").is_none())
            .collect();
        if settled.len() >= count {
            return Ok(settled);
        }
        time::sleep(Duration::from_millis(100)).await;
    }
}

/// Starts a dream of `keeper`'s, and returns its ID.
async fn dream(daemon: &Daemon) -> Result<String> {
    let (_, started) = daemon
        .cli_json(&["bot", "dream", "--json", "keeper"])
        .await?;
    Ok(started["id"].as_str().context("no dream id")?.to_owned())
}

/// The state `keeper`'s dream `id` settles in.
async fn settled_dream(daemon: &Daemon, id: &str) -> Result<serde_json::Value> {
    loop {
        let (_, listed) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        let state = listed
            .as_array()
            .and_then(|listed| listed.iter().find(|listed| listed["id"] == id))
            .map(|listed| listed["state"].clone())
            .with_context(|| format!("dream {id} is not listed: {listed}"))?;
        if state != "preparing" && state.get("dreaming").is_none() {
            return Ok(state);
        }
        time::sleep(Duration::from_millis(100)).await;
    }
}

async fn fired(daemon: &Daemon, reminder: &str) -> Result<String> {
    loop {
        let (_, listed) = daemon
            .cli_json(&["bot", "reminders", "--json", "keeper"])
            .await?;
        let state = listed
            .as_array()
            .and_then(|listed| listed.iter().find(|listed| listed["id"] == reminder))
            .map(|listed| listed["state"].clone())
            .with_context(|| format!("reminder {reminder} is not listed: {listed}"))?;
        if let Some(run) = state["fired"]["run"].as_str() {
            return Ok(run.to_owned());
        }
        ensure!(
            state == "pending",
            "reminder {reminder} settled otherwise: {state}"
        );
        time::sleep(Duration::from_millis(100)).await;
    }
}

/// One fake tailscaled per host. The listener port identifies the server
/// node and each ephemeral source port belongs to the client node.
async fn local_api(
    listener: tokio::net::UnixListener,
    server: std::net::SocketAddr,
    mut caller: tokio::sync::watch::Receiver<Option<u64>>,
) -> Result<()> {
    loop {
        let (socket, _) = tokio::select! {
            accepted = listener.accept() => accepted?,
            closed = caller.changed() => {
                if closed.is_err() {return Ok(());}
                continue;
            }
        };
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let addr: std::net::SocketAddr = line
            .trim()
            .strip_prefix("GET /localapi/v0/whois?addr=")
            .and_then(|request| request.strip_suffix(" HTTP/1.1"))
            .context("bad whois request")?
            .parse()?;
        ensure!(addr.ip() == server.ip());
        let mut headers = String::new();
        loop {
            line.clear();
            ensure!(reader.read_line(&mut line).await? > 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        ensure!(
            headers
                .to_lowercase()
                .contains("host: local-tailscaled.sock\r\n")
        );
        let caller_user = *caller.borrow();
        let (status, body) = if addr == server {
            ("200 OK", json!({"Node":{"ID":1,"User":42}}))
        } else if let Some(user) = caller_user {
            ("200 OK", json!({"Node":{"ID":2,"User":user,"Tags":null}}))
        } else {
            ("404 Not Found", json!({}))
        };
        let body = body.to_string();
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        reader.get_mut().write_all(reply.as_bytes()).await?;
    }
}

#[tokio::test]
async fn tailnet_admission_and_delegation() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let fixture = |daemon: &Daemon| -> Result<_> {
        let socket = daemon.root.path().join("tailscaled.sock");
        daemon.append(&format!(
            "\n[server.tailnet]\nlisten = \"127.0.0.1:0\"\nlocalapi = {}\n",
            toml_string(&socket)?
        ))?;
        Ok(tokio::net::UnixListener::bind(socket)?)
    };
    let incoming = fixture(&peer)?;
    let outgoing = fixture(&origin)?;
    let mut owner = peer
        .command()?
        .env("RUST_LOG", "info")
        .stderr(Stdio::piped())
        .spawn()?;
    time::timeout(
        Duration::from_secs(45),
        exercise_tailnet(&origin, &mut owner, incoming, outgoing),
    )
    .await
    .context("tailnet test timed out")??;
    stop(&mut owner).await
}

async fn exercise_tailnet(
    origin: &Daemon,
    owner: &mut Child,
    incoming: tokio::net::UnixListener,
    outgoing: tokio::net::UnixListener,
) -> Result<()> {
    use viz_client::{core::Link, protocol::Refusal};
    let mut logs = BufReader::new(owner.stderr.take().context("missing log")?).lines();
    let address = loop {
        let line = logs
            .next_line()
            .await?
            .context("listener failed to start")?;
        if let Some((_, address)) = line.split_once("tailnet listening on ") {
            break address.trim().parse::<std::net::SocketAddr>()?;
        }
    };
    let (remote, policy) = tokio::sync::watch::channel(Some(99));
    let (local, identity) = tokio::sync::watch::channel(Some(42));
    let server_api = tokio::spawn(local_api(incoming, address, policy));
    let client_api = tokio::spawn(local_api(outgoing, address, identity));
    origin.append(&format!("\n[environments.peer]\nendpoint = \"tailnet://{address}\"\n[client]\nenvironment = \"peer\"\n"))?;
    let config = Some(origin.config.as_path());
    let endpoint = viz_config::Component::Client
        .load::<viz_config::Client>(config)?
        .endpoint(config)?;

    // Even a pipelined invalid length gets only the admission decision.
    let mut raw = tokio::net::TcpStream::connect(address).await?;
    raw.write_u32(u32::MAX).await?;
    let frame = read_raw_frame(&mut raw).await?.context("missing refusal")?;
    ensure!(serde_json::from_slice::<serde_json::Value>(&frame)? == json!({"refused":"OtherUser"}));
    match raw.read_u8().await {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
            ) => {}
        result => bail!("unexpected data after refusal: {result:?}"),
    }
    let (mut refused, gate) = SlowSession::start(&endpoint, None);
    gate.store(true, Ordering::Release);
    let mut core = Core::default();
    loop {
        let event = refused.events.recv().await.context("session ended")?;
        if let SessionEvent::Disconnected { error, .. } = &event {
            ensure!(
                matches!(error, Error::Refused(Refusal::OtherUser)) && error.is_permanent(),
                "{error}"
            );
            let effects = core.update(Msg::Session(Box::new(event)));
            ensure!(matches!(effects.as_slice(), [Effect::Lost { .. }]));
            ensure!(matches!(core.link(), Link::Refused(Refusal::OtherUser)));
            break;
        }
    }
    remote.send(Some(42))?;
    local.send(None)?;
    let (mut retry, gate) = SlowSession::start(&endpoint, None);
    gate.store(true, Ordering::Release);
    loop {
        let event = retry.events.recv().await.context("session ended")?;
        if let SessionEvent::Disconnected { error, .. } = event {
            ensure!(
                matches!(error, Error::Refused(Refusal::Unidentified)) && !error.is_permanent(),
                "{error}"
            );
            break;
        }
    }
    local.send(Some(42))?;
    retry.wait_connected().await?;
    ensure!(refused.events.try_recv().is_err());

    let mut server = origin.spawn()?;
    let client = connect(&mut server, &origin.endpoint()).await?;
    let parent = client.request(&LaunchThread::default()).await?.thread;
    let child = tool(
        &client,
        parent,
        "agent_spawn",
        json!({"text":"over TCP","environment":"peer"}),
    )
    .await?;
    let id = child["id"].as_str().context("missing child")?.parse()?;
    let completed = wait_task(&client, parent, id).await?;
    ensure!(completed["result"] == "echo: over TCP", "{completed}");
    stop(&mut server).await?;
    drop((remote, local));
    server_api.await??;
    client_api.await??;
    Ok(())
}

/// CLI and picker discovery use the gateway while proxied calls reach the peer.
#[tokio::test]
async fn a_proxied_client_discovers_the_gateway_explicitly() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    origin.link_peer("alias", peer.socket.as_path())?;
    let mut owner = peer.spawn()?;
    let mut server = origin.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        drop(connect(&mut owner, &peer.endpoint()).await?);
        let gateway = connect(&mut server, &origin.endpoint()).await?;
        let remote = Client::connect(&origin.endpoint(), Some("peer")).await?;
        ensure!(
            remote.hello.environment == "peer",
            "proxy reached the wrong server"
        );
        let listed = origin
            .cli(&["env", "list", "--json", "--on", "peer"])
            .await?;
        ensure!(
            listed.contains(r#""alias""#),
            "the CLI's catalog came from the peer: {listed}"
        );
        let list = remote.client.request(&ListEnvironments {}).await?;
        ensure!(
            matches!(list.environments.as_slice(), [only] if only.id == "peer"),
            "unexpected peer roster: {:?}",
            list.environments
        );
        let (mut session, gate) = SlowSession::start(&origin.endpoint(), None);
        gate.store(true, Ordering::Release);
        session.wait_connected().await?;
        let _watch = session.handle.switch_environment("peer".into(), None);
        session.wait_connected().await?;
        let live = session.handle.live().context("missing peer session")?;
        ensure!(live.environment == "peer");
        ensure!(
            live.environments()
                .await?
                .iter()
                .any(|env| env.id == "alias"),
            "the picker lost the gateway roster on the peer"
        );
        // The proxy must preserve bytes read alongside the gateway hello too:
        // write the handshake and a peer-served call in the same packet.
        let mut stream = tokio::net::UnixStream::connect(&origin.socket).await?;
        let hello_req = encode(&RequestFrame::new(
            1,
            HELLO,
            &HelloRequest {
                protocol: PROTOCOL_VERSION,
                environment: Some("peer".to_owned()),
                caller: Caller::Operator,
            },
        )?)?;
        let list_req = encode(&RequestFrame::new(
            2,
            ListThreads::NAME,
            &ListThreads::default(),
        )?)?;
        let mut requests = pack_frame(&hello_req);
        requests.extend_from_slice(&pack_frame(&list_req));
        stream.write_all(&requests).await?;
        let hello_frame = read_raw_frame(&mut stream)
            .await?
            .context("proxy dropped hello reply")?;
        let list_frame = read_raw_frame(&mut stream)
            .await?
            .context("proxy dropped list reply")?;
        let ServerFrame::Response(hello_resp) = decode::<ServerFrame>(&hello_frame)? else {
            bail!("expected hello response");
        };
        let hello: Hello = decode(&hello_resp.result.expect("hello ok").0)?;
        let ServerFrame::Response(list_resp) = decode::<ServerFrame>(&list_frame)? else {
            bail!("expected list response");
        };
        let threads: ThreadList = decode(&list_resp.result.expect("list ok").0)?;
        ensure!(
            hello.environment == "peer" && threads.threads.is_empty(),
            "the proxy dropped bytes buffered after its hello: {hello:?} {threads:?}"
        );
        let error = Client::connect(&origin.endpoint(), Some("alias"))
            .await
            .expect_err("a peer answering as another environment was accepted");
        ensure!(
            matches!(&error, Error::Environment { expected, actual }
                if expected == "alias" && actual == "peer"),
            "the proxy did not validate the peer identity: {error}"
        );
        drop(gateway);
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    stop(&mut owner).await?;
    result.context("gateway catalog test timed out")?
}

/// Proxied clients share their peer's one link, each on a session of its
/// own that ends when the client closes: more clients than a link holds
/// sessions, one after another, all connect and are answered, over a peer
/// connection.
#[tokio::test]
async fn proxied_clients_share_one_link_and_free_their_sessions() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    let mut owner = peer.spawn()?;
    let mut server = origin.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        drop(connect(&mut owner, &peer.endpoint()).await?);
        let gateway = connect(&mut server, &origin.endpoint()).await?;
        for _ in 0..=viz_client::MAX_SESSIONS {
            let remote = Client::connect(&origin.endpoint(), Some("peer")).await?;
            ensure!(
                remote.hello.environment == "peer",
                "proxy reached the wrong server"
            );
            remote.client.request(&ListThreads::default()).await?;
        }
        drop(gateway);
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    stop(&mut owner).await?;
    result.context("shared link test timed out")?
}

/// A peer's children are followed together, holding none of the requests
/// the peer takes at once: more children than that all launch and run side
/// by side, and each one's end is seen promptly.
#[tokio::test]
async fn many_remote_children_are_followed_without_holding_the_peer() -> Result<()> {
    /// More than the origin sends a peer at once.
    const CHILDREN: usize = 30;
    /// Well under the 25 seconds a child holding a request would block the
    /// rest for.
    const PROMPTLY: Duration = Duration::from_secs(15);
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    let mut owner = peer.spawn()?;
    let mut server = origin.spawn()?;
    let result = time::timeout(Duration::from_secs(120), async {
        drop(connect(&mut owner, &peer.endpoint()).await?);
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let mut children = Vec::new();
        for index in 0..CHILDREN {
            let release = origin.root.path().join(format!("release-{index}"));
            let arguments = json!({
                "text": format!("hold {}", release.display()),
                "title": format!("Child {index}"),
                "environment": "peer",
                "request_id": format!("child-{index}"),
            });
            let spawned = tool(&client, parent, "agent_spawn", arguments).await?;
            let id: ThreadId = spawned["id"].as_str().context("no child id")?.parse()?;
            children.push((id, release));
        }

        time::timeout(PROMPTLY, async {
            for (_, release) in &children {
                wait_file(&release.with_extension("started")).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("children waited on each other to launch")??;

        for (_, release) in &children {
            fs::write(release, "")?;
        }
        time::timeout(PROMPTLY, async {
            for (id, release) in &children {
                let ended = wait_task(&client, parent, *id).await?;
                let expected = format!("echo: hold {}", release.display());
                ensure!(
                    ended["status"] == "completed" && ended["result"] == expected.as_str(),
                    "{ended}"
                );
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("children's ends were seen late")??;
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    stop(&mut owner).await?;
    result.context("many remote children test timed out")?
}

/// The child ID returned while the peer host is unreachable is the ID the
/// peer eventually stores. A follow-up reuses it while the earlier run remains
/// readable.
#[tokio::test]
async fn a_pending_remote_child_keeps_one_thread_id() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    let mut server = origin.spawn()?;
    time::timeout(Duration::from_secs(70), async {
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let first = json!({
            "text": "first delivery",
            "title": "Remote child",
            "environment": "peer",
            "request_id": "first-delivery",
        });
        let pending = tool(&client, parent, "agent_spawn", first.clone()).await?;
        ensure!(
            pending["started"] == false && pending["status"] == "queued",
            "{pending}"
        );
        let again = tool(&client, parent, "agent_spawn", first).await?;
        ensure!(
            again["id"] == pending["id"],
            "a key delegated twice: {again}"
        );

        let mut owner = peer.spawn()?;
        let peer_client = connect(&mut owner, &peer.endpoint()).await?;
        let id: ThreadId = pending["id"].as_str().context("no child id")?.parse()?;
        let landed = wait_task(&client, parent, id).await?;
        ensure!(
            landed["status"] == "completed" && landed["result"] == "echo: first delivery",
            "the remote child did not complete: {landed}"
        );
        let run: RunId = landed["run"].as_str().context("no run id")?.parse()?;
        let threads = peer_client.request(&ListThreads::default()).await?.threads;
        ensure!(threads.iter().any(|child| {
            child.id == id
                && child.parent == Some(parent)
                && child.parent_environment.as_deref() == Some("smoke")
        }));

        let delivered = DeliveredChild {
            parent,
            id,
            first_run: run,
        };
        verify_remote_follow_ups(&client, &peer_client, delivered).await?;
        stop(&mut owner).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("remote delegation test timed out")??;
    stop(&mut server).await
}

/// A remote child whose first delegated run completed.
struct DeliveredChild {
    parent: ThreadId,
    id: ThreadId,
    first_run: RunId,
}

async fn verify_remote_follow_ups(
    client: &TestClient,
    peer_client: &TestClient,
    delivered: DeliveredChild,
) -> Result<()> {
    let DeliveredChild {
        parent,
        id,
        first_run,
    } = delivered;
    let follow_up =
        |text: &str, key: &str| json!({ "text": text, "thread": id, "request_id": key });
    let second = tool(
        client,
        parent,
        "agent_send",
        follow_up("second delivery", "second"),
    )
    .await?;
    ensure!(
        second["id"] == id.to_string(),
        "a follow-up started another child: {second}"
    );
    let waited = wait_task(client, parent, id).await?;
    ensure!(waited["result"] == "echo: second delivery", "{waited}");
    let earlier = tool(
        client,
        parent,
        "agent_show",
        json!({ "thread": id, "run": first_run }),
    )
    .await?;
    ensure!(earlier["result"] == "echo: first delivery", "{earlier}");
    let listed = tool(client, parent, "agent_list", json!({})).await?;
    ensure!(
        listed["children"].as_array().map(Vec::len) == Some(1),
        "{listed}"
    );
    ensure!(
        peer_client
            .request(&ListThreads::default())
            .await?
            .threads
            .len()
            == 1
    );

    // A remote child's question, with a body too large to inline, is read
    // whole and answered from the parent.
    tool(
        client,
        parent,
        "agent_send",
        follow_up("big-form", "large-question"),
    )
    .await?;
    let asked = wait_end(client, parent, id).await?;
    ensure!(asked["end"].get("question").is_some(), "{asked}");
    let question = tool(client, parent, "agent_question", json!({ "thread": id })).await?;
    let question = &question["question"];
    ensure!(question.to_string().contains("A large form"), "{question}");
    tool(
        client,
        parent,
        "agent_answer",
        json!({
            "thread": id,
            "request": question["id"],
            "answer": { "accept": { "fields": { "answer": { "text": "ok" } } } },
        }),
    )
    .await?;
    let answered = wait_task(client, parent, id).await?;
    ensure!(answered["result"] == "echo: big-form ok", "{answered}");
    Ok(())
}

/// The owner commits the launch but the bridge drops the reply. Cancellation
/// must remain pending until it has reached the already-running child.
#[tokio::test]
async fn cancelling_after_a_lost_launch_reply_stops_the_remote_child() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/drop_launch_reply.py");
    let dropped = origin.root.path().join("dropped");
    let bridge = origin.root.path().join("bridge.sock");
    let release = peer.root.path().join("release");
    let started = peer.root.path().join("release.started");
    origin.link_peer("peer", &bridge)?;
    let mut owner = peer.spawn()?;
    let mut proxy = Command::new("python3")
        .arg(fixture)
        .arg(&bridge)
        .arg(peer.socket.as_path())
        .env("VIZ_TEST_DROPPED", &dropped)
        .kill_on_drop(true)
        .spawn()?;
    let mut server = origin.spawn()?;
    time::timeout(Duration::from_secs(45), async {
        let peer_client = connect(&mut owner, &peer.endpoint()).await?;
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let text = format!("hold {}", release.display());
        let child = tool(
            &client,
            parent,
            "agent_spawn",
            json!({ "text": text, "environment": "peer" }),
        )
        .await?;
        ensure!(
            child["started"] == false && child["status"] == "queued",
            "{child}"
        );
        let child: ThreadId = child["id"].as_str().context("no child id")?.parse()?;
        ensure!(fs::read_to_string(&dropped)? == child.to_string());
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        tool(&client, parent, "agent_cancel", json!({ "thread": child })).await?;
        // Leave the link down past one retry. The origin cannot settle yet.
        time::sleep(Duration::from_millis(1_200)).await;
        let pending = tool(&client, parent, "agent_show", json!({ "thread": child })).await?;
        ensure!(pending["status"] == "queued", "{pending}");
        ensure!(proxy.wait().await?.success());
        std::os::unix::fs::symlink(peer.socket.as_path(), &bridge)?;
        loop {
            let state = tool(&client, parent, "agent_show", json!({ "thread": child })).await?;
            if state["started"] == true {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        fs::write(&release, "")?;
        let cancelled = wait_task(&client, parent, child).await?;
        ensure!(cancelled["status"] == "cancelled", "{cancelled}");
        let cancelled_run: RunId = cancelled["run"]
            .as_str()
            .context("the cancelled task has no run")?
            .parse()?;
        let run = peer_client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: child,
                run: Some(cancelled_run),
                timeout_ms: Some(1_000),
            })
            .await?;
        ensure!(run.run.is_some_and(|run| run.state == RunState::Cancelled));
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("lost launch reply test timed out")??;
    stop(&mut server).await?;
    stop(&mut owner).await
}

/// A child's question ends the parent's wait, and the parent answers it
/// through its task. Another thread can neither see that task nor answer it.
#[tokio::test]
async fn a_subagent_question_is_seen_and_answered_from_the_parent() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let stranger = client.request(&LaunchThread::default()).await?.thread;
        let task = spawn_task(&client, parent, "ask").await?;
        let asked = wait_end(&client, parent, task).await?;
        let question = &asked["end"]["question"];
        ensure!(question.to_string().contains("Which color?"), "{asked}");
        let answer = json!({
            "thread": task,
            "request": question["id"],
            "answer": { "accept": { "fields": { "color": { "text": "teal" } } } },
        });
        for (name, arguments) in [
            ("agent_show", json!({ "thread": task })),
            ("agent_answer", answer.clone()),
            ("agent_send", json!({ "thread": task, "text": "not yours" })),
        ] {
            let refused = tool(&client, stranger, name, arguments).await;
            ensure!(
                refused.is_err(),
                "a thread that did not delegate the task reached it with {name}"
            );
        }
        tool(&client, parent, "agent_answer", answer).await?;
        let result = wait_task(&client, parent, task).await?;
        ensure!(
            result["result"] == "echo: color teal",
            "the child did not get the answer: {result}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("question test timed out")?
}

/// Cancelling a running subagent stops its child.
#[tokio::test]
async fn cancelling_a_subagent_stops_its_child() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let task = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        tool(&client, parent, "agent_cancel", json!({ "thread": task })).await?;
        fs::write(&release, "")?;
        let outcome = wait_task(&client, parent, task).await?;
        ensure!(
            outcome["status"] == "cancelled",
            "task did not cancel: {outcome}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("cancel test timed out")?
}

/// Stopping everything on the parent reaches its running subagent: its child
/// is stopped while its turn still holds, not after it ends.
#[tokio::test]
async fn stopping_a_parent_stops_its_subagent() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let child = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        client
            .request(&StopThread {
                thread: parent,
                scope: StopScope::All,
            })
            .await?;
        // The hold is never released before the child's turn ends, so only a
        // stop can end it.
        let waited = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: child,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        fs::write(&release, "")?;
        ensure!(
            waited.end == WaitEnd::Done
                && waited
                    .run
                    .as_ref()
                    .is_some_and(|run| run.state.status() == RunStatus::Cancelled),
            "the child kept running after its parent stopped: {waited:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("parent stop test timed out")?
}

/// Input sent to a busy subagent steers its turn, and the task follows the
/// work into that input's run: it is not reported cancelled, and waiting
/// returns the steering input's answer.
#[tokio::test]
async fn a_steered_subagent_task_follows_the_steering_input() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let task = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        daemon
            .cli(&["thread", "send", &task.to_string(), "follow up"])
            .await?;
        fs::write(&release, "")?;
        let waited = wait_task(&client, parent, task).await?;
        ensure!(
            waited["status"] == "completed" && waited["result"] == "echo: follow up",
            "the task did not follow the steering input: {waited}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("steered subagent test timed out")?
}

/// Steering a followed turn waits until its open tools finish before the
/// queued prompt starts; the followed turn then settles and the next prompt
/// answers as usual.
#[tokio::test]
async fn steering_a_followed_turn_waits_for_its_tools_to_close() -> Result<()> {
    use viz_client::protocol::ToolCallStatus;

    let secrets = tempfile::tempdir()?;
    let harness = env_secret_file(secrets.path(), "ECHO_ACP_TITLE", "1")?;
    let daemon = Daemon::configured("followed-tool", "", &harness)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let hold = daemon.root.path().join("hold");
        let first = send(&client, thread, &format!("hold {}", hold.display())).await?;
        wait_file(&hold.with_extension("started")).await?;
        let release = daemon.root.path().join("release");
        client
            .request(&UpdateThread {
                thread,
                title: Patch::Set(format!("followed-tool:{}", release.display())),
                project: Patch::Keep,
            })
            .await?;
        fs::write(&hold, "")?;
        ensure!(
            wait_answer(&client, thread, first).await? == format!("echo: hold {}", hold.display()),
            "the first prompt did not finish"
        );
        wait_file(&release.with_extension("started")).await?;

        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let entries = all_entries(&client, thread).await?;
            let state = client.request(&ReadThreadState { thread }).await?.state;
            let begun = entries
                .iter()
                .any(|entry| matches!(entry.data, EntryData::Continued));
            let open = live_tool(state.live.as_ref(), "background-tool")
                .is_some_and(|tool| tool.status == ToolCallStatus::InProgress);
            if begun && open {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the followed turn did not show its open tool: {state:?}"
            );
            time::sleep(Duration::from_millis(20)).await;
        }

        let second = send(&client, thread, "follow up").await?;
        let steering_grace = time::Instant::now() + Duration::from_millis(600);
        loop {
            let waited = client
                .request(&WaitThread {
                    until: WaitUntil::Done,
                    thread,
                    run: Some(second),
                    timeout_ms: Some(100),
                })
                .await?;
            ensure!(
                waited.run.as_ref().map(|run| &run.state) == Some(&RunState::Queued),
                "the steering prompt started while the followed turn's tool was open: {waited:?}"
            );
            if time::Instant::now() >= steering_grace {
                break;
            }
            time::sleep(Duration::from_millis(50)).await;
        }

        fs::write(&release, "")?;
        ensure!(
            wait_answer(&client, thread, second).await? == "echo: follow up",
            "the steered prompt did not answer"
        );
        let entries = all_entries(&client, thread).await?;
        let status = tool_calls(&entries, "background-tool")
            .first()
            .map(|tool| tool.status);
        ensure!(
            status == Some(ToolCallStatus::Completed),
            "the followed turn's tool ended {status:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("steered followed turn test timed out")?
}

/// The CLI launches, steers, waits for, and manages a thread under
/// idempotency keys, reporting each wait as a machine-readable outcome.
#[tokio::test]
async fn the_cli_drives_a_thread_with_keys_and_outcomes() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let launch = ["thread", "new", "--json", "--key", "cli-launch", "hello"];
        let (_, first) = daemon.cli_json(&launch).await?;
        let (_, again) = daemon.cli_json(&launch).await?;
        ensure!(
            first == again && first["key"] == "cli-launch",
            "a repeated key launched again: {first} {again}"
        );
        let thread = first["thread"].as_str().context("no thread")?.to_owned();
        let run = first["run"].as_str().context("no run")?.to_owned();
        let (_, waited) = daemon
            .cli_json(&["thread", "wait", "--json", &thread, "--run", &run])
            .await?;
        ensure!(
            waited["outcome"] == "completed" && waited["answer"] == "echo: hello",
            "the run did not complete: {waited}"
        );
        // A run that does not exist, or that belongs to another thread, is not
        // found rather than an idle thread.
        let (_, other) = daemon
            .cli_json(&["thread", "new", "--json", "other"])
            .await?;
        let other = other["thread"].as_str().context("no thread")?.to_owned();
        let unknown = RunId::new().to_string();
        for (target, missing) in [(&thread, &unknown), (&other, &run)] {
            let (code, waited) = daemon
                .cli_json(&["thread", "wait", "--json", target, "--run", missing])
                .await?;
            ensure!(
                code == Some(EXIT_NOT_FOUND) && waited["outcome"] == "not_found",
                "a missing run was not reported: {code:?} {waited}"
            );
        }
        manage_a_thread_through_the_cli(&daemon, &thread).await
    })
    .await;
    stop(&mut server).await?;
    result.context("CLI thread test timed out")?
}

async fn manage_a_thread_through_the_cli(daemon: &Daemon, thread: &str) -> Result<()> {
    let send = [
        "thread", "send", "--json", "--key", "cli-send", thread, "again",
    ];
    let (_, first) = daemon.cli_json(&send).await?;
    let (_, again) = daemon.cli_json(&send).await?;
    ensure!(
        first["run"] == again["run"],
        "a repeated key sent again: {first} {again}"
    );
    let idle = daemon.cli(&["thread", "wait", thread]).await?;
    ensure!(idle.trim() == "echo: again", "{idle:?}");
    let (_, updated) = daemon
        .cli_json(&["thread", "update", "--json", thread, "--title", "Renamed"])
        .await?;
    ensure!(updated["title"] == "Renamed", "{updated}");
    daemon.cli(&["thread", "archive", thread]).await?;
    let archived = daemon.cli(&["thread", "list", "--archived"]).await?;
    ensure!(archived.contains("Renamed"), "{archived}");
    daemon.cli(&["thread", "unarchive", thread]).await?;
    let (_, shown) = daemon
        .cli_json(&["thread", "show", "--json", thread])
        .await?;
    ensure!(
        shown["thread"] == thread && shown["status"] == "idle",
        "{shown}"
    );
    let missing = ThreadId::new().to_string();
    let (code, gone) = daemon
        .cli_json(&["thread", "wait", "--json", &missing])
        .await?;
    ensure!(
        code == Some(EXIT_NOT_FOUND) && gone["outcome"] == "not_found",
        "a missing thread was not reported: {code:?} {gone}"
    );
    Ok(())
}

/// Shell completion offers live values for what each argument names: a
/// thread's ID, a harness, and the environment of `--on`.
#[tokio::test]
async fn completion_offers_live_values_by_argument() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, launched) = daemon.cli_json(&["thread", "new", "--json"]).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        for (words, wanted) in [
            (&["viz", "thread", "show", ""][..], thread.as_str()),
            (&["viz", "harness", "options", ""][..], "echo"),
            (&["viz", "thread", "list", "--on", ""][..], "smoke"),
        ] {
            let output = viz_command()
                .arg("--")
                .args(words)
                .env("COMPLETE", "nushell")
                .env("VIZ_SOCKET", daemon.socket.as_path())
                .env("HOME", daemon.root.path())
                .output()
                .await?;
            let records: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)
                .with_context(|| String::from_utf8_lossy(&output.stderr).into_owned())?;
            ensure!(
                records.iter().any(|record| record["value"] == wanted),
                "completing {words:?} did not offer {wanted}: {records:?}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("completion test timed out")?
}

/// The CLI launches, sends, and waits, and a wait outlives the server it
/// waits on: it reconnects across a restart, follows the interrupted turn
/// into its continuation, and prints that answer.
#[tokio::test]
async fn a_cli_wait_reconnects_across_a_server_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let (_, launched) = daemon
            .cli_json(&["thread", "new", "--json", "durable"])
            .await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let first = daemon.cli(&["thread", "wait", &thread]).await?;
        ensure!(first.trim() == "echo: durable", "{first:?}");
        let release = daemon.root.path().join("release");
        let hold = format!("hold {}", release.display());
        daemon.cli(&["thread", "send", &thread, &hold]).await?;
        while !release.with_extension("started").exists() {
            time::sleep(Duration::from_millis(25)).await;
        }
        let wait = ["thread", "wait", "--json", &thread];
        let waiting = daemon.cli_status(&wait);
        tokio::pin!(waiting);
        tokio::select! {
            output = &mut waiting => bail!("the wait returned while the turn was held: {output:?}"),
            () = time::sleep(Duration::from_millis(500)) => {}
        }
        terminate(&mut server, &mut client).await?;
        // The harness from before the restart may still be holding.
        fs::write(&release, "")?;
        server = daemon.spawn()?;
        let output = waiting.await?;
        let waited: serde_json::Value = serde_json::from_slice(&output.stdout)
            .with_context(|| String::from_utf8_lossy(&output.stderr).into_owned())?;
        ensure!(
            output.status.success()
                && waited["outcome"] == "completed"
                && waited["answer"]
                    .as_str()
                    .is_some_and(|answer| answer.ends_with("Continue from where you left off.")),
            "the wait did not follow the turn across the restart: {waited}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("CLI wait across restart timed out")?
}

/// Waiting on a thread stops on its question, naming the request the user
/// answers by ID, and on a timeout, each with its own exit status.
#[tokio::test]
async fn a_thread_wait_reports_questions_and_timeouts() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, launched) = daemon.cli_json(&["thread", "new", "--json", "ask"]).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let (code, asked) = daemon
            .cli_json(&["thread", "wait", "--json", &thread])
            .await?;
        ensure!(
            code == Some(EXIT_QUESTION) && asked["message"] == "Which color?",
            "the wait did not stop on the question: {asked}"
        );
        let request = asked["request"].as_str().context("no request ID")?;
        let wrong = HarnessRequestId::new().to_string();
        let refused = daemon
            .cli_status(&["thread", "answer", &thread, "--request", &wrong, "red"])
            .await?;
        ensure!(refused.status.code() == Some(EXIT_NOT_FOUND), "{refused:?}");
        daemon
            .cli(&["thread", "answer", &thread, "--request", request, "teal"])
            .await?;
        let answered = daemon.cli(&["thread", "wait", &thread]).await?;
        ensure!(answered.trim() == "echo: color teal", "{answered:?}");
        let release = daemon.root.path().join("release");
        let hold = format!("hold {}", release.display());
        daemon.cli(&["thread", "send", &thread, &hold]).await?;
        let (code, waited) = daemon
            .cli_json(&["thread", "wait", "--json", "--timeout", "1", &thread])
            .await?;
        ensure!(
            code == Some(EXIT_TIMED_OUT) && waited["outcome"] == "timed_out",
            "the wait did not time out: {waited}"
        );
        fs::write(&release, "")?;
        ensure!(
            daemon
                .cli(&["thread", "wait", &thread])
                .await?
                .contains("echo: hold")
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("thread wait outcome test timed out")?
}

/// `viz thread draft` changes a thread's draft only at the revision it
/// read, as the composers do, and reports a conflict otherwise.
#[tokio::test]
async fn drafts_change_only_at_the_revision_read() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, launched) = daemon.cli_json(&["thread", "new", "--json"]).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let draft = async |command: &str, rest: &[&str]| {
            let mut args = vec!["thread", "draft", command, "--json", &thread];
            args.extend_from_slice(rest);
            daemon.cli_json(&args).await
        };
        let (_, saved) = draft("set", &["first"]).await?;
        let first = saved["saved"]["revision"]
            .as_u64()
            .context("no revision")?
            .to_string();
        let (code, conflict) = draft("set", &["second"]).await?;
        ensure!(
            code == Some(EXIT_CONFLICT),
            "a draft was overwritten: {conflict}"
        );
        let (_, saved) = draft("set", &["--revision", &first, "second"]).await?;
        let second = saved["saved"]["revision"].as_u64().context("no revision")?;
        let (_, read) = draft("read", &[]).await?;
        ensure!(read["revision"].as_u64() == Some(second), "{read}");
        let (code, _) = draft("clear", &["--revision", &first]).await?;
        ensure!(
            code == Some(EXIT_CONFLICT),
            "a stale revision discarded the draft"
        );
        draft("clear", &["--revision", &second.to_string()]).await?;
        let (_, gone) = draft("read", &[]).await?;
        ensure!(gone.is_null(), "the draft survived: {gone}");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("draft test timed out")?
}

/// A project's status, diff, and files read without any thread, across its
/// repository's worktrees; a directory outside the repository is refused.
#[tokio::test]
async fn project_git_reads_need_no_thread() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let feature = daemon.root.path().join("feature");
    let feature = feature.to_str().context("UTF-8 path")?;
    git(&repo, &["worktree", "add", "-q", "-b", "feature", feature])?;
    fs::write(repo.join("notes.txt"), "draft\n")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let path = repo.to_str().context("UTF-8 path")?;
        daemon
            .cli(&["project", "add", path, "--name", "demo"])
            .await?;
        let (_, statuses) = daemon
            .cli_json(&["project", "status", "--json", "demo"])
            .await?;
        let statuses = statuses.as_array().context("statuses are a list")?;
        let changed = |checkout: &str| {
            statuses
                .iter()
                .find(|status| status["checkout"] == checkout)
                .map(|status| status["changes"]["unstaged"] != serde_json::json!([]))
        };
        ensure!(
            changed(path) == Some(true) && changed(feature) == Some(false),
            "status missed a worktree or its changes: {statuses:?}"
        );
        let (_, diff) = daemon
            .cli_json(&["project", "diff", "--json", "demo"])
            .await?;
        ensure!(diff["unstaged"] != serde_json::json!([]), "{diff}");
        let (_, clean) = daemon
            .cli_json(&["project", "diff", "--json", "demo", "--worktree", feature])
            .await?;
        ensure!(clean["unstaged"] == serde_json::json!([]), "{clean}");
        let files = daemon.cli(&["project", "files", "demo", "notes"]).await?;
        ensure!(files.contains("notes.txt"), "{files}");
        let outside = daemon.root.path().to_str().context("UTF-8 path")?;
        let refused = daemon
            .cli_status(&["project", "status", "demo", "--worktree", outside])
            .await?;
        ensure!(!refused.status.success(), "a foreign directory was read");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("project git test timed out")?
}

/// Deleting a thread with its worktree reports a removal that failed after
/// the deletion committed, instead of claiming success.
#[tokio::test]
async fn a_failed_worktree_removal_is_a_partial_deletion() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let path = repo.to_str().context("UTF-8 path")?;
        let launch = ["thread", "new", "--json", "--project", path, "--worktree"];
        let (_, launched) = daemon.cli_json(&launch).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let (_, shown) = daemon
            .cli_json(&["thread", "show", "--json", &thread])
            .await?;
        let worktree = shown["worktree"]["path"].as_str().context("no worktree")?;
        let parent = Path::new(worktree)
            .parent()
            .context("worktree has a parent")?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o555))?;
        // A superuser ignores directory permissions, so nothing would fail.
        if fs::write(parent.join("probe"), "").is_ok() {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
            return Ok(());
        }
        let deleted = daemon
            .cli_json(&["thread", "delete", "--json", "--remove-worktree", &thread])
            .await;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
        let (code, deleted) = deleted?;
        ensure!(
            code == Some(EXIT_PARTIAL) && deleted["removal_failed"]["path"] == worktree,
            "the failed removal was not reported: {code:?} {deleted}"
        );
        let gone = daemon.cli_status(&["thread", "show", &thread]).await?;
        ensure!(gone.status.code() == Some(EXIT_NOT_FOUND), "{gone:?}");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("partial deletion test timed out")?
}

/// Each keyed send merged into one queued prompt keeps its own key: a
/// retry of the second after a lost reply replays it instead of appending
/// it again, and its key is refused for a different input.
#[tokio::test]
async fn a_merged_send_replays_under_its_own_key() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        send(&client, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        let keyed = |text: &str| SendInput {
            thread,
            prompt: Some(Prompt::new(text)),
            request_id: Some(IdempotencyKey::generate()),
        };
        let first = client.request(&keyed("first")).await?.run;
        let second_input = keyed("second");
        let second = client.request(&second_input).await?.run;
        ensure!(first == second, "the second send did not merge");
        ensure!(
            client.request(&second_input).await?.run == second,
            "the retried send was not replayed"
        );
        let reused = SendInput {
            prompt: Some(Prompt::new("different")),
            ..second_input
        };
        ensure!(
            client.request(&reused).await.is_err(),
            "a key was accepted for a different input"
        );

        fs::write(&release, "")?;
        let answer = wait_answer(&client, thread, first).await?;
        ensure!(
            answer == "echo: first\n\nsecond",
            "the retry changed the merged prompt: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("merged send replay test timed out")?
}

/// A delegating parent that lost a delivery's reply cancels its key on the
/// child's environment: a delivery that has not arrived is fenced and
/// refused whenever it does, and one accepted first is returned, with the
/// run it queued stopped.
#[tokio::test]
async fn a_cancelled_delivery_is_never_accepted() -> Result<()> {
    use viz_client::protocol::{CancelDelivery, DeliveryCancelled};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let delivery = |child, text: &str, key: &IdempotencyKey| LaunchThread {
            identity: LaunchIdentity::Preallocated {
                child,
                parent,
                request_id: key.clone(),
            },
            prompt: Some(Prompt::new(text)),
            ..LaunchThread::default()
        };

        let child = ThreadId::new();
        let key = IdempotencyKey::generate();
        let cancel = CancelDelivery {
            thread: child,
            request_id: key.clone(),
        };
        ensure!(client.request(&cancel).await? == DeliveryCancelled::Fenced);
        ensure!(
            client
                .request(&delivery(child, "late", &key))
                .await
                .is_err(),
            "a fenced delivery was accepted"
        );
        ensure!(client.request(&cancel).await? == DeliveryCancelled::Fenced);

        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let child = ThreadId::new();
        let key = IdempotencyKey::generate();
        let launched = client
            .request(&delivery(
                child,
                &format!("hold {}", release.display()),
                &key,
            ))
            .await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let cancel = CancelDelivery {
            thread: child,
            request_id: key,
        };
        ensure!(client.request(&cancel).await? == DeliveryCancelled::Accepted { launched });
        fs::write(&release, "")?;
        let run = launched.run.context("the delivery queued no run")?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: child,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(
            outcome.run.map(|run| run.state) == Some(RunState::Cancelled),
            "the accepted delivery's run was not stopped"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("delivery fence test timed out")?
}

async fn wait_pending_state(client: &mut TestClient, thread: ThreadId) -> Result<ThreadState> {
    loop {
        let change = client.recv().await.context("thread watch closed")?;
        if let Change::Thread {
            thread: changed,
            change: ThreadChange::State(state),
            ..
        } = change
            && changed == thread
            && state
                .requests
                .iter()
                .any(|request| request.state == viz_client::protocol::RequestState::Pending)
        {
            return Ok(*state);
        }
    }
}

#[tokio::test]
async fn a_rolled_back_answer_leaves_the_harness_question_answerable() -> Result<()> {
    use viz_client::protocol::{WatchWorkspace, WorkspaceChange};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(15), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        client.watch_thread(thread).await?;
        let release = daemon.root.path().join("answered");
        let run = send(&client, thread, &format!("ask-hold {}", release.display())).await?;
        let state = wait_pending_state(&mut client, thread).await?;
        let request = state.requests[0].id;
        let directory = WatchWorkspace {
            stream: WatchGeneration(42),
            next: false,
        };
        let state = client.request(&directory).await?.state;
        ensure!(state.iter().any(|change| matches!(
            change,
            WorkspaceChange::ThreadUpsert { thread: summary }
                if summary.id == thread && summary.awaiting_question
        )));

        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            // Saving the answer succeeds, but its trigger also writes a table
            // the writer cannot account for, so the transaction rolls back
            // before it commits. The effect must not have run.
            sqlx::raw_sql(
                "CREATE TABLE answer_test_unclassified (id INTEGER PRIMARY KEY);
                 CREATE TRIGGER fail_answer_commit AFTER UPDATE OF state_kind ON run_requests
                 WHEN OLD.state_kind = 'pending' AND NEW.state_kind = 'answered'
                 BEGIN INSERT INTO answer_test_unclassified VALUES (1); END;",
            )
            .execute(&mut db)
            .await?;
        }
        let answer = |color: &str| AnswerRequest {
            thread,
            request,
            answer: RequestAnswer::Accept {
                fields: BTreeMap::from([("color".into(), FormValue::Text(color.into()))]),
            },
            on_behalf_of: None,
        };
        let rejected = client.request(&answer("red")).await;
        ensure!(
            matches!(
                &rejected,
                Err(Error::Rpc {
                    code: ErrorCode::INTERNAL,
                    message,
                    ..
                }) if message.contains("no capture disposition")
            ),
            "expected the unclassified write to roll the answer back, got {rejected:?}"
        );
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            sqlx::raw_sql("DROP TRIGGER fail_answer_commit")
                .execute(&mut db)
                .await?;
        }
        client.request(&answer("blue")).await?;
        loop {
            let notification = client.connection.notifications.recv().await.context("directory watch closed")?;
            if let viz_client::protocol::Notification::WorkspaceDelta(delta) = notification
                && delta.stream == directory.stream && delta.change.iter().any(|change| matches!(
                    change, WorkspaceChange::ThreadUpsert { thread: summary }
                        if summary.id == thread && summary.status == ThreadStatus::Working && !summary.awaiting_question
                )) {break;}
        }
        fs::write(release, "")?;
        ensure!(
            wait_answer(&client, thread, run).await? == "echo: color blue",
            "the harness should receive only the committed answer"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("answer rollback test timed out")?
}

#[tokio::test]
async fn an_answer_commits_while_the_harness_is_busy() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(15), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        client.watch_thread(thread).await?;
        let ready = daemon.root.path().join("ready-to-read");
        let run = send(&client, thread, &format!("ask-busy {}", ready.display())).await?;
        let state = wait_pending_state(&mut client, thread).await?;
        let answered = client
            .request(&AnswerRequest {
                thread,
                request: state.requests[0].id,
                answer: RequestAnswer::Accept {
                    fields: BTreeMap::from([("color".into(), FormValue::Text("teal".into()))]),
                },
                on_behalf_of: None,
            })
            .await?;
        ensure!(matches!(
            answered.state,
            viz_client::protocol::RequestState::Answered { .. }
        ));
        fs::write(ready, "")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: color teal");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("busy harness answer test timed out")?
}

/// A form larger than a state page stays discoverable, is read in full on
/// demand over the content plane, and can still be answered.
#[tokio::test]
async fn an_oversized_pending_form_is_reachable_and_answerable() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let Some(Change::ThreadSnapshot { .. }) = client.watch_thread(thread).await? else {
            bail!("thread watch did not return a snapshot");
        };
        let run = send(&client, thread, "big-form").await?;
        let state = wait_pending_state(&mut client, thread).await?;
        ensure!(
            state.requests.len() == 1,
            "the pending form was not found in thread state"
        );
        ensure!(
            serde_json::to_vec(&state)?.len() <= limits::PAGE_WIRE_BYTES,
            "the bounded state notification exceeded one page"
        );
        let request = state.requests[0].clone();
        ensure!(
            matches!(request.body, RequestBodyView::Deferred { .. }),
            "the oversized form was not deferred"
        );
        ensure!(
            state.requests_next.is_none(),
            "one pending form should not need another page"
        );

        let page = client
            .request(&ListRequests {
                thread,
                after: None,
                limit: Some(10),
            })
            .await?;
        ensure!(
            page.requests.len() == 1
                && page.requests[0].id == request.id
                && matches!(page.requests[0].body, RequestBodyView::Deferred { .. }),
            "the pending form was not listed as a projection"
        );

        let requests = client.requests();
        let body = viz_client::content::request_body(&requests, thread, request.id).await?;
        ensure!(
            serde_json::to_vec(&body)?.len() > limits::MAX_MESSAGE_BYTES,
            "the fixture form fits a control frame and does not test the boundary"
        );
        let RequestBody::Question { fields, .. } = &body else {
            bail!("expected a form question");
        };
        ensure!(
            fields
                .iter()
                .find(|field| field.name == "answer")
                .and_then(|field| field.description.as_deref())
                .is_some_and(|description| description.len() > 1_000_000),
            "the content-plane read lost the original fields"
        );

        let mut hydrated = state.clone();
        client.hydrate_thread_state(thread, &mut hydrated).await?;
        ensure!(
            hydrated.requests.len() == 1
                && matches!(hydrated.requests[0].body, RequestBodyView::Deferred { .. }),
            "watch hydration fetched the full form instead of leaving it bounded"
        );

        let answered = client
            .request(&AnswerRequest {
                thread,
                request: request.id,
                answer: RequestAnswer::Accept {
                    fields: BTreeMap::from([("answer".into(), FormValue::Text("ok".into()))]),
                },
                on_behalf_of: None,
            })
            .await?;
        ensure!(
            answered.thread == thread
                && answered.request == request.id
                && answered.run == run
                && matches!(
                    answered.state,
                    viz_client::protocol::RequestState::Answered { .. }
                ),
            "the pending form answer was not acknowledged minimally"
        );
        ensure!(
            wait_answer(&client, thread, run).await? == "echo: big-form ok",
            "the harness did not receive the answer"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("oversized form test timed out")?
}

/// A request-page read finds the deleted thread without ending the watch
/// session.
#[tokio::test]
async fn a_thread_deleted_during_live_state_hydration_is_survivable() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let Some(Change::ThreadSnapshot { .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline before the race");
        };
        send(&writer, thread, "big-form").await?;
        let mut state = writer.request(&ReadThreadState { thread }).await?.state;
        for _ in 0..300 {
            if !state.requests.is_empty() {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
            state = writer.request(&ReadThreadState { thread }).await?.state;
        }
        ensure!(!state.requests.is_empty(), "the pending form never arrived");

        let mut pending = 0_u32;
        while let Ok(Some(_)) = time::timeout(Duration::from_millis(250), viewer.recv()).await {
            pending += 1;
        }
        ensure!(pending > 0, "the pending form produced no notification");
        writer
            .request(&DeleteThread {
                thread,
                remove_worktree: false,
            })
            .await?;

        let missing = writer
            .request(&ListRequests {
                thread,
                after: None,
                limit: Some(1),
            })
            .await;
        ensure!(
            matches!(
                missing,
                Err(Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                })
            ),
            "ListRequests on a deleted thread returned {missing:?}"
        );

        let listed = viewer.request(&ListThreads::default()).await?;
        ensure!(
            listed.threads.iter().all(|summary| summary.id != thread),
            "the deleted thread was still listed"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("deletion race test timed out")?
}

/// Output the harness sends after its turn ended is saved as a turn of its
/// own, through the same loop as a prompt: a tool call it reports there gets
/// its terminal's output, which an autonomous turn used to drop.
#[tokio::test]
async fn autonomous_output_fills_terminal_output() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let answer = complete(&client, thread, "background").await?;
        ensure!(
            answer == "echo: background",
            "the prompt answered {answer:?}"
        );
        loop {
            let page = client
                .request(&ListEntries {
                    thread,
                    anchor: EntryAnchor::Latest,
                    limit: Some(50),
                })
                .await?;
            let output = page.entries.iter().find_map(|entry| match &entry.data {
                EntryData::Transcript(entry) => match &entry.body {
                    Body::Tool(call) if call.id == "fixture-background" => call
                        .terminals
                        .first()
                        .map(|terminal| terminal.output.clone()),
                    Body::Text(_)
                    | Body::Thought(_)
                    | Body::Media(_)
                    | Body::Tool(_)
                    | Body::Plan(_)
                    | Body::Compaction(_)
                    | Body::SessionMessage(_) => None,
                },
                EntryData::Prompt { .. }
                | EntryData::ToolUpdate { .. }
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            });
            if output
                .as_deref()
                .is_some_and(|output| output.contains("from-terminal"))
            {
                return Ok(());
            }
            time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    stop(&mut server).await?;
    result.context("the autonomous tool call never showed its terminal output")?
}

/// Autonomous output buffered while no turn runs joins the next prompt's turn
/// when that prompt starts before a followed turn claims it, rather than
/// becoming a separate turn of its own.
#[tokio::test]
async fn idle_output_joins_the_prompt_whose_start_it_races() -> Result<()> {
    let secrets = tempfile::tempdir()?;
    let harness = env_secret_file(secrets.path(), "ECHO_ACP_TITLE", "1")?;
    let daemon = Daemon::configured("idle-before-prompt", "", &harness)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let hold = daemon.root.path().join("hold");
        let first = send(&client, thread, &format!("hold {}", hold.display())).await?;
        wait_file(&hold.with_extension("started")).await?;

        let title = daemon.root.path().join("idle-title");
        client
            .request(&UpdateThread {
                thread,
                title: Patch::Set(format!("before-prompt:{}", title.display())),
                project: Patch::Keep,
            })
            .await?;
        fs::write(&hold, "")?;
        ensure!(
            wait_answer(&client, thread, first).await?
                == format!("echo: hold {}", hold.display()),
            "the first prompt did not finish"
        );
        // The title update is sent by the server between its idle check and
        // the queued prompt; the fixture emits autonomous output before
        // answering it, while no turn is running.
        wait_file(&title.with_extension("started")).await?;
        let second_release = daemon.root.path().join("second");
        let second_prompt = format!("hold {}", second_release.display());
        let second = send(&client, thread, &second_prompt).await?;
        fs::write(&title, "")?;
        wait_file(&second_release.with_extension("started")).await?;
        let running = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(second),
                timeout_ms: Some(100),
            })
            .await?;
        ensure!(
            running.end == WaitEnd::TimedOut
                && running.run.as_ref().map(|run| &run.state) == Some(&RunState::Running),
            "the second prompt was not running while its batch was due: {running:?}"
        );
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let entries = all_entries(&client, thread).await?;
            if tool_calls(&entries, "idle-before-prompt")
                .first()
                .is_some_and(|tool| {
                    tool.status == viz_client::protocol::ToolCallStatus::Completed
                })
            {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "idle output was not published while the second prompt ran"
            );
            time::sleep(Duration::from_millis(20)).await;
        }
        fs::write(&second_release, "")?;
        ensure!(
            wait_answer(&client, thread, second).await? == format!("echo: {second_prompt}"),
            "the second prompt did not answer"
        );

        let entries = all_entries(&client, thread).await?;
        let runs: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(entry.data, EntryData::Run(_)).then_some(index)
            })
            .collect();
        ensure!(
            runs.len() == 2,
            "idle output became a separate turn: {} runs",
            runs.len()
        );
        let idle = entries
            .iter()
            .position(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Transcript(entry)
                        if matches!(&entry.body, Body::Tool(tool) if tool.id == "idle-before-prompt")
                )
            })
            .context("the idle output was not stored")?;
        ensure!(
            runs[0] < idle && idle < runs[1],
            "idle output was not folded into the second prompt's turn: idle at {idle}, runs at {runs:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("idle output prompt-race test timed out")?
}

/// The handshake carries the configured harnesses and bots, and a background
/// harness catalog probe pushes its updated catalog as `harnesses.changed`.
#[tokio::test]
async fn hello_carries_catalogs_and_harness_probe_pushes_its_update() -> Result<()> {
    let (daemon, release) = Daemon::gated()?;
    daemon.declare("[bots.reviewer]\nname = \"Reviewer\"")?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let hello = client.hello();
        let echo = hello
            .harnesses
            .iter()
            .find(|harness| harness.id == "echo")
            .context("hello did not list the configured harness")?;
        ensure!(
            echo.options.is_empty(),
            "the gated harness was probed before release: {echo:?}"
        );
        let bot = hello
            .bots
            .iter()
            .find(|bot| bot.handle.as_str() == "reviewer")
            .context("hello did not list the configured bot")?;
        ensure!(
            bot.name == "Reviewer" && bot.declared,
            "unexpected bot descriptor in hello: {bot:?}"
        );

        // Subscribe to the workspace so the server pushes catalog changes.
        client.start_session(None).await?;
        let _ = client.watch_workspace().await?;
        fs::write(&release, "")?;
        loop {
            let change = time::timeout(Duration::from_secs(10), client.recv())
                .await
                .context("timed out waiting for the harness update")?
                .context("closed before the harness update arrived")?;
            let Change::Harnesses(harnesses) = change else {
                continue;
            };
            let echo = harnesses
                .iter()
                .find(|harness| harness.id == "echo")
                .context("the pushed harness list dropped the echo harness")?;
            if !echo.options.is_empty() {
                return Ok(());
            }
        }
    })
    .await;
    stop(&mut server).await?;
    result.context("hello catalog push test timed out")?
}

/// A catalog probe that finished between the handshake and the workspace
/// watch subscription still reaches the session once its watch is live.
#[tokio::test]
async fn harness_probe_completed_before_watch_subscription_is_not_missed() -> Result<()> {
    let (daemon, release) = Daemon::gated()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let WatchHold {
            endpoint,
            held,
            release: release_watch,
        } = WatchHold::start(
            daemon.root.path().join("gated-watch.sock"),
            daemon.socket.as_path().to_owned(),
        )?;
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let _session = SessionHandle::start(Ok(endpoint), None, move |event| {
            if events.send(event).is_err() {
                eprintln!("a session event arrived after the test stopped reading");
            }
        });
        held.await
            .context("the session never asked for the workspace baseline")?;

        fs::write(&release, "")?;
        loop {
            let fresh = TestClient::connect(&daemon.endpoint(), None).await?;
            if fresh
                .hello()
                .harnesses
                .iter()
                .any(|harness| harness.id == "echo" && !harness.options.is_empty())
            {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        ensure!(
            release_watch.send(()).is_ok(),
            "the workspace watch hold stopped"
        );
        wait_for_probed_echo(&mut received).await
    })
    .await;
    stop(&mut server).await?;
    result.context("harness watch race test timed out")?
}

fn has_probed_echo<'a>(harnesses: impl IntoIterator<Item = &'a Harness>) -> bool {
    harnesses
        .into_iter()
        .any(|harness| harness.id == "echo" && !harness.options.is_empty())
}

async fn wait_for_probed_echo(
    received: &mut tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
) -> Result<()> {
    loop {
        let event = time::timeout(Duration::from_secs(10), received.recv())
            .await
            .context("timed out waiting for the session to learn the harness catalog")?
            .context("the session ended before learning the harness catalog")?;
        let harnesses = match event {
            SessionEvent::Connected {
                hello, harnesses, ..
            } => {
                if has_probed_echo(harnesses.iter().chain(&hello.harnesses)) {
                    return Ok(());
                }
                continue;
            }
            SessionEvent::Change {
                change: Change::Harnesses(harnesses),
                ..
            } => harnesses,
            SessionEvent::Disconnected { error, .. } => bail!("the session disconnected: {error}"),
            SessionEvent::Fatal(detail) => bail!("the session failed: {detail}"),
            SessionEvent::Endpoint(_)
            | SessionEvent::Change { .. }
            | SessionEvent::WatchThreadFailed { .. }
            | SessionEvent::WatchGitFailed { .. } => continue,
        };
        ensure!(
            has_probed_echo(harnesses.iter()),
            "the harness update did not include the probed catalog: {harnesses:?}"
        );
        return Ok(());
    }
}

/// Probing a model returns the harness a new connection's `Hello` lists
/// afterwards, with the model's thinking levels, so a client can replace its
/// copy outright.
#[tokio::test]
async fn a_model_probe_returns_the_listed_harness() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let probed = client
            .request(&HarnessOptions {
                harness: "echo".to_owned(),
                model: "deep".to_owned(),
            })
            .await?
            .harness;
        let levels = |harness: &Harness| {
            harness
                .options
                .iter()
                .filter(|option| option.role() == OptionRole::Model)
                .flat_map(ConfigOption::choices)
                .find(|choice| choice.value == "deep")
                .and_then(|choice| choice.thinking.as_ref())
                .map(|thinking| {
                    thinking
                        .choices
                        .iter()
                        .map(|choice| choice.value.clone())
                        .collect::<Vec<_>>()
                })
        };
        ensure!(
            levels(&probed).as_deref() == Some(&["low".to_owned(), "high".to_owned()][..]),
            "the probed harness lacks the model's levels: {probed:?}"
        );
        let fresh = TestClient::connect(&daemon.endpoint(), None).await?;
        let listed = &fresh.hello().harnesses;
        ensure!(
            listed.iter().find(|harness| harness.id == "echo") == Some(&probed),
            "the probe returned {probed:?}, but the list holds {listed:?}"
        );
        check_model_configuration(&client, daemon.root.path()).await
    })
    .await;
    stop(&mut server).await?;
    result.context("model probe test timed out")?
}

async fn check_model_configuration(client: &TestClient, root: &Path) -> Result<()> {
    let launched = client
        .request(&LaunchThread {
            prompt: Some(Prompt::new("configured")),
            ..LaunchThread::default()
        })
        .await?;
    let thread = launched.thread;
    ensure!(
        wait_answer(client, thread, launched.run.context("missing launch run")?).await?
            == "echo: echo"
    );

    let configure = |level: &str| ConfigureThread {
        thread,
        harness: None,
        changes: [("model", "deep"), ("effort", level)]
            .into_iter()
            .map(|(option, value)| OptionChange {
                option: option.to_owned(),
                value: OptionValue::Select(value.to_owned()),
            })
            .collect(),
    };
    ensure!(
        client.request(&configure("invalid")).await.is_err(),
        "the server accepted an invalid final choice"
    );
    ensure!(
        complete(client, thread, "configured").await? == "echo: echo",
        "the rejected batch changed the running model"
    );
    let release = root.join("configuration-hold");
    let run = send(client, thread, &format!("hold {}", release.display())).await?;
    while !release.with_extension("started").exists() {
        time::sleep(Duration::from_millis(10)).await;
    }
    client.request(&configure("low")).await?;
    let state = client.request(&ReadThreadState { thread }).await?.state;
    for (id, value) in [("model", "deep"), ("effort", "low")] {
        ensure!(
            state.options.iter().any(|option| {
                option.id == id && option.value() == OptionValue::Select(value.to_owned())
            }),
            "the committed batch did not show {id}={value}"
        );
    }
    fs::write(&release, [])?;
    wait_answer(client, thread, run).await?;
    ensure!(
        complete(client, thread, "configured").await? == "echo: deep/low",
        "the thread owner did not apply both changes in order"
    );
    Ok(())
}

fn git(repo: &Path, args: &[&str]) -> Result<()> {
    let result = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()?;
    ensure!(
        result.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

fn init_repo(repo: &Path) -> Result<()> {
    fs::create_dir(repo)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "viz"],
        &["config", "user.email", "viz@example.invalid"],
        &["commit", "-q", "--allow-empty", "-m", "initial"],
    ] {
        git(repo, args)?;
    }
    Ok(())
}

#[tokio::test]
async fn switching_a_branch_notifies_directory_watchers() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let mut driver = connect(&mut server, &endpoint).await?;
        let project = driver
            .request(&CreateProject {
                path: repo.to_str().context("UTF-8 path")?.to_owned(),
                name: None,
            })
            .await?
            .project;
        ensure!(project.head.branch() == Some("main"));
        driver.watch_workspace().await?;
        let head = repo.join(".git/HEAD");
        let backup = repo.join("saved-head");
        fs::rename(&head, &backup)?;
        let failed = driver.next_head(project.id).await?;
        ensure!(
            matches!(failed, viz_client::protocol::CheckoutHead::Unavailable(_)),
            "unreadable HEAD became {failed:?}"
        );
        fs::rename(backup, head)?;
        git(&repo, &["switch", "-c", "observed"])?;
        while driver.next_head(project.id).await?.branch() != Some("observed") {}
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("git switch did not reach the directory watch")?
}

/// A launch without an explicit checkout runs in the project's own directory.
#[tokio::test]
async fn a_launch_without_a_checkout_runs_in_the_project() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let project = client
            .request(&CreateProject {
                path: repo.to_str().context("UTF-8 path")?.to_owned(),
                name: None,
            })
            .await?
            .project
            .path;
        let launch = |worktree| LaunchThread {
            placement: Placement {
                project: Some(project.clone()),
                worktree,
                ..Placement::default()
            },
            ..LaunchThread::default()
        };
        for worktree in [None, Some(WorktreeTarget::Local)] {
            let thread = client.request(&launch(worktree.clone())).await?.thread;
            let state = client.request(&ReadThreadState { thread }).await?.state;
            ensure!(
                state.cwd == project && state.worktree.is_none(),
                "a launch with {worktree:?} ran in {} ({:?})",
                state.cwd,
                state.worktree
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("checkout launch test timed out")?
}

/// A thread that continues in a new session, after a move or a harness
/// switch, seeds it once with its history and what changed; the prompt after
/// that goes out alone. A switch launches the new harness with its changes.
#[tokio::test]
async fn a_continued_thread_seeds_its_next_session_once() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let feature = daemon.root.path().join("feature");
    let feature = feature.to_str().context("UTF-8 path")?.to_owned();
    git(&repo, &["worktree", "add", "-q", "-b", "feature", &feature])?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let project = client
            .request(&CreateProject {
                path: repo.to_str().context("UTF-8 path")?.to_owned(),
                name: None,
            })
            .await?
            .project
            .path;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("remember gamma")),
                placement: Placement {
                    project: Some(project),
                    ..Placement::default()
                },
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let run = launched.run.context("expected run")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: remember gamma");
        let from = client.request(&ReadThreadState { thread }).await?.state.cwd;
        let to = client
            .request(&viz_client::protocol::MoveThread {
                thread,
                worktree: WorktreeTarget::Existing {
                    path: feature.clone(),
                },
            })
            .await?
            .cwd;
        let send = async |text: &str| {
            let sent = client
                .request(&SendInput {
                    thread,
                    prompt: Some(Prompt::new(text)),
                    request_id: None,
                })
                .await?;
            wait_answer(&client, thread, sent.run).await
        };
        let seeded = send("after the move").await?;
        ensure!(
            seeded.contains(&format!("changed from {from} to {to}"))
                && seeded.contains("]\nremember gamma\n")
                && seeded.ends_with("after the move"),
            "the moved thread's first prompt was not seeded: {seeded:?}"
        );
        ensure!(send("and again").await? == "echo: and again");

        client
            .request(&ConfigureThread {
                thread,
                harness: Some("other".to_owned()),
                changes: vec![OptionChange {
                    option: "model".to_owned(),
                    value: OptionValue::Select("deep".to_owned()),
                }],
            })
            .await?;
        let switched = send("after the switch").await?;
        ensure!(
            switched.contains("changed from echo to other")
                && switched.contains("]\nand again\n")
                && switched.ends_with("after the switch"),
            "the switched thread's first prompt was not seeded: {switched:?}"
        );
        let configured = send("configured").await?;
        ensure!(
            configured.starts_with("echo: deep/"),
            "the new harness did not launch with the switch's changes: {configured:?}"
        );
        ensure!(
            client
                .request(&ReadThreadState { thread })
                .await?
                .state
                .harness
                == "other"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("continued seed test timed out")?
}

/// A setup failure stays durable across a daemon restart, and an explicit
/// retry opens the session without waiting for a prompt.
#[tokio::test]
async fn setup_failure_survives_restart_and_retry_opens_without_a_prompt() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client
            .request(&LaunchThread {
                placement: Placement {
                    harness: Some("broken".into()),
                    ..Placement::default()
                },
                ..LaunchThread::default()
            })
            .await?
            .thread;

        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_some()
        })
        .await?;
        ensure!(
            state.status == ThreadStatus::Failed,
            "a failed setup must show as failed: {:?}",
            state.status
        );
        let failure = state
            .setup_failure
            .as_ref()
            .context("the failed state lost its setup failure")?;
        ensure!(
            failure.reason == SetupFailureReason::Spawn,
            "a harness that exits before initializing is a spawn failure: {failure:?}"
        );
        ensure!(
            failure.detail.contains("closed") || failure.detail.contains("exited"),
            "the failure detail does not name the harness exit: {failure:?}"
        );

        let attempts_path = daemon.root.path().join("attempts");
        wait_for_attempts(&attempts_path, 1).await?;
        ensure!(
            attempts(&attempts_path)? == 1,
            "setup is not retried automatically: {}",
            attempts(&attempts_path)?
        );

        stop(&mut server).await?;
        drop(client);
        server = daemon.spawn()?;
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state
                .setup_failure
                .as_ref()
                .is_some_and(|failure| failure.reason == SetupFailureReason::Spawn),
            "the restart lost the setup failure: {:?}",
            state.setup_failure
        );
        ensure!(
            state.status == ThreadStatus::Failed,
            "the restart lost the failed status: {:?}",
            state.status
        );

        fs::write(daemon.root.path().join("fixed"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 2).await?;
        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_none()
        })
        .await?;
        ensure!(
            state.status != ThreadStatus::Failed,
            "retrying setup left the thread failed: {:?}",
            state.status
        );
        ensure!(
            attempts(&attempts_path)? == 2,
            "the retry did not run setup again exactly once: {}",
            attempts(&attempts_path)?
        );
        let answer = complete(&client, thread, "after retry").await?;
        ensure!(
            answer == "echo: after retry",
            "the retried setup did not answer: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("setup failure restart test timed out")?
}

/// A prompt launch records its setup failure through the same boundary as
/// background preparation, and settling the failed run does not erase it.
#[tokio::test]
async fn prompt_launch_records_setup_failure() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("hello")),
                placement: Placement {
                    harness: Some("broken".into()),
                    ..Placement::default()
                },
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let run = launched
            .run
            .context("a prompt launch did not start a run")?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        let failed = matches!(
            outcome.run.as_ref().map(|run| &run.state),
            Some(RunState::Failed { .. })
        );
        ensure!(
            failed,
            "the prompt did not fail when setup failed: {:?}",
            outcome.run
        );

        let state = client.request(&ReadThreadState { thread }).await?.state;
        let failure = state
            .setup_failure
            .as_ref()
            .context("the prompt path lost its setup failure after settlement")?;
        ensure!(
            failure.reason == SetupFailureReason::Spawn,
            "the prompt path misclassified its setup failure: {failure:?}"
        );
        let attempts_path = daemon.root.path().join("attempts");
        wait_for_attempts(&attempts_path, 1).await?;
        ensure!(
            attempts(&attempts_path)? == 1,
            "the prompt path retried setup automatically: {}",
            attempts(&attempts_path)?
        );

        fs::write(daemon.root.path().join("fixed"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 2).await?;
        wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_none()
        })
        .await?;
        let answer = complete(&client, thread, "after prompt retry").await?;
        ensure!(
            answer.ends_with("after prompt retry"),
            "the retried prompt setup did not answer: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("prompt setup failure test timed out")?
}

/// A retry killed while the harness is still opening leaves the failure
/// actionable for the restarted daemon.
#[tokio::test]
async fn setup_retry_survives_crash_before_the_session_opens() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client
            .request(&LaunchThread {
                placement: Placement {
                    harness: Some("broken".into()),
                    ..Placement::default()
                },
                ..LaunchThread::default()
            })
            .await?
            .thread;
        wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_some()
        })
        .await?;
        let attempts_path = daemon.root.path().join("attempts");
        wait_for_attempts(&attempts_path, 1).await?;

        fs::write(daemon.root.path().join("stall"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 2).await?;
        stop(&mut server).await?;
        drop(client);
        server = daemon.spawn()?;

        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        // The interrupted retry is still requested, so the restarted server
        // opens again on its own; it stalls too.
        wait_for_attempts(&attempts_path, 3).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.setup_failure.is_some(),
            "the retry cleared the failure before the session opened: {:?}",
            state.setup_failure
        );
        ensure!(
            state.status == ThreadStatus::Failed,
            "the crash left the thread in the wrong status: {:?}",
            state.status
        );

        // A retry made while that open stalls is not lost when it fails.
        fs::remove_file(daemon.root.path().join("stall"))?;
        fs::write(daemon.root.path().join("fixed"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 4).await?;
        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_none()
        })
        .await?;
        ensure!(
            state.status != ThreadStatus::Failed,
            "the post-crash retry left the thread failed: {:?}",
            state.status
        );
        let answer = complete(&client, thread, "after crash retry").await?;
        ensure!(
            answer == "echo: after crash retry",
            "the post-crash retry did not answer: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("setup retry crash test timed out")?
}

/// A missing harness executable is a configuration error, not a transient
/// spawn failure.
#[tokio::test]
async fn permanent_spawn_failure_is_an_invalid_option() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client
            .request(&LaunchThread {
                placement: Placement {
                    harness: Some("missing".into()),
                    ..Placement::default()
                },
                ..LaunchThread::default()
            })
            .await?
            .thread;
        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_some()
        })
        .await?;
        let failure = state
            .setup_failure
            .as_ref()
            .context("a missing harness did not record a setup failure")?;
        ensure!(
            failure.reason == SetupFailureReason::InvalidOption,
            "a missing executable must be an invalid option: {failure:?}"
        );
        ensure!(
            failure.detail.contains("viz-missing-harness"),
            "the failure detail does not name the missing executable: {failure:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("permanent spawn failure test timed out")?
}

/// Stopping a busy thread with pending steering input cancels that pending run
/// and moves its prompt into the thread's server draft (appended to any
/// existing draft) in the same transaction.
#[tokio::test]
async fn stop_moves_pending_input_into_thread_draft() -> Result<()> {
    stop_pending_input_into_draft(Some("existing draft"), "existing draft\n\nfirst\n\nsecond").await
}

/// With an empty composer, the stopped prompt becomes the thread's draft,
/// the one its composer opens.
#[tokio::test]
async fn stop_into_an_empty_composer_creates_the_thread_draft() -> Result<()> {
    stop_pending_input_into_draft(None, "first\n\nsecond").await
}

async fn stop_pending_input_into_draft(existing: Option<&str>, expected: &str) -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftWritten, ReadDraft, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let draft_id = DraftId::for_thread(thread);
        if let Some(existing) = existing {
            let written = client
                .request(&SaveDraft {
                    draft: Draft {
                        id: draft_id,
                        prompt: Prompt::new(existing),
                        updated_at: 1,
                    },
                    expected_revision: None,
                })
                .await?;
            ensure!(matches!(written, DraftWritten::Saved { .. }));
        }

        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let held = send(&client, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        let pending = send(&client, thread, "first").await?;
        let merged = send(&client, thread, "second").await?;
        ensure!(pending == merged, "second send did not merge into pending");

        client
            .request(&StopThread {
                thread,
                scope: StopScope::Turn,
            })
            .await?;
        fs::write(&release, "")?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(held),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(outcome.end == WaitEnd::Done, "the stopped turn did not end");

        let pending_wait = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(pending),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(
            pending_wait.run.as_ref().map(|run| &run.state) == Some(&RunState::Cancelled),
            "pending input was not cancelled on stop: {pending_wait:?}"
        );

        let draft = client
            .request(&ReadDraft { draft: draft_id })
            .await?
            .context("thread draft disappeared")?;
        ensure!(
            draft.prompt.text == expected,
            "stop did not append pending input to the thread draft: {:?}",
            draft.prompt.text
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("stop-to-draft test timed out")?
}

/// Steering input merges into the queued prompt only if the merged prompt
/// keeps every reference: a queued prompt ending in an open code fence would
/// swallow the input's link, so that send is refused and the queued prompt
/// is left as it was.
#[tokio::test]
async fn a_merge_that_would_hide_a_reference_is_refused() -> Result<()> {
    use viz_client::protocol::PromptRef;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        send(&client, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        let queued = send(&client, thread, "```\nfn main() {}").await?;
        let mut linked = Prompt::new("see ");
        let link = linked.reference(
            "a.rs",
            PromptRef::File {
                path: "a.rs".into(),
                directory: false,
            },
        );
        linked.text.push_str(&link);
        let refused = client
            .request(&SendInput {
                thread,
                prompt: Some(linked),
                request_id: None,
            })
            .await;
        ensure!(refused.is_err(), "the merge was accepted: {refused:?}");
        fs::write(&release, "")?;
        let answer = wait_answer(&client, thread, queued).await?;
        ensure!(
            answer.contains("fn main() {}") && !answer.contains("a.rs"),
            "the queued prompt changed: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("refused merge test timed out")?
}

/// A stop committed while the harness is still working wins the run. The
/// response that arrives afterwards stays in the transcript as evidence, and
/// the cancellation reaches the harness while that response is outstanding.
#[tokio::test]
async fn stop_wins_over_a_late_response() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let path = daemon.root.path().join("slow");
        let run = send(&client, thread, &format!("slow {}", path.display())).await?;
        let started = daemon.root.path().join("slow.started");
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        let stopped = client
            .request(&StopThread {
                thread,
                scope: StopScope::Run { run },
            })
            .await?;
        ensure!(
            stopped
                .run
                .as_ref()
                .is_some_and(|stopped| stopped.id == run && stopped.state == RunState::Running),
            "the stop did not commit against the running attempt: {stopped:?}"
        );

        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(
            outcome.end == WaitEnd::Done,
            "the stopped attempt never ended"
        );
        let state = outcome.run.context("no run in the wait result")?.state;
        ensure!(
            state == RunState::Cancelled,
            "the late response reclassified the run as {state:?}"
        );

        let cancels = fs::read_to_string(daemon.root.path().join("slow.cancels"))?;
        ensure!(
            cancels.lines().count() >= 2,
            "the winning stop was not re-delivered while the response was outstanding: {cancels:?}"
        );

        let page = client
            .request(&ListEntries {
                thread,
                anchor: EntryAnchor::Latest,
                limit: Some(10),
            })
            .await?;
        let answer = page.entries.iter().any(|entry| {
            matches!(&entry.data, EntryData::Transcript(entry)
                if matches!(&entry.body, Body::Text(text)
                    if text.text.starts_with("echo: slow")))
        });
        ensure!(answer, "the late response was discarded instead of kept");
        let end = page
            .entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Run(end) => Some(end),
                EntryData::Prompt { .. }
                | EntryData::Transcript(_)
                | EntryData::ToolUpdate { .. }
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the stopped run has no end entry")?;
        ensure!(
            end.stop_reason == Some(StopReason::Cancelled) && end.answer.is_none(),
            "the late response settled the run: {end:?}"
        );

        let later = client
            .request(&StopThread {
                thread,
                scope: StopScope::Run { run },
            })
            .await?;
        ensure!(
            later
                .run
                .as_ref()
                .is_some_and(|later| later.state == RunState::Cancelled),
            "a later stop changed the settled outcome: {later:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("late-response stop test timed out")?
}

/// A stop whose harness ignores cancellation re-delivers `session/cancel`
/// until the grace expires, then settles the turn cancelled and lets the
/// thread start a fresh session for its next prompt.
#[tokio::test]
async fn a_harness_ignoring_cancel_does_not_hold_a_stopped_turn_open() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let path = daemon.root.path().join("stubborn");
        let run = send(&client, thread, &format!("stubborn {}", path.display())).await?;
        wait_file(&path.with_extension("started")).await?;

        let stopped = time::Instant::now();
        client
            .request(&StopThread {
                thread,
                scope: StopScope::Run { run },
            })
            .await?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        let state = outcome.run.context("no run in the wait result")?.state;
        ensure!(
            state == RunState::Cancelled,
            "the stopped turn settled as {state:?}"
        );
        ensure!(
            stopped.elapsed() >= Duration::from_secs(1),
            "the harness was not given its cancellation grace: {:?}",
            stopped.elapsed()
        );
        let cancels = fs::read_to_string(path.with_extension("cancels"))?;
        ensure!(
            cancels.lines().count() >= 2,
            "cancellation was not re-delivered before the grace expired: {cancels:?}"
        );
        let answer = complete(&client, thread, "again").await?;
        ensure!(
            answer.ends_with("again"),
            "the thread did not answer after the stopped turn: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("ignored-cancel stop test timed out")?
}

/// Calls viz tool `name` as `thread`'s agent does, through its harness's
/// MCP server, and returns the tool's JSON result.
async fn tool(
    client: &TestClient,
    thread: ThreadId,
    name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value> {
    let run = send(client, thread, &format!("mcp {name} {arguments}")).await?;
    let answer = wait_answer(client, thread, run).await?;
    let text = answer.strip_prefix("echo: ").unwrap_or(&answer);
    if let Some(error) = text.strip_prefix("error: ") {
        bail!("{name} failed: {error}");
    }
    Ok(serde_json::from_str(text)?)
}

/// Starts a subagent of `parent` on `text`, through `parent`'s tools.
async fn spawn_task(client: &TestClient, parent: ThreadId, text: &str) -> Result<ThreadId> {
    let task = tool(client, parent, "agent_spawn", json!({ "text": text })).await?;
    Ok(task["id"].as_str().context("no child id")?.parse()?)
}

/// Waits through `parent`'s tools until its subagent `task` finishes or asks,
/// and returns how the wait ended.
async fn wait_end(
    client: &TestClient,
    parent: ThreadId,
    task: ThreadId,
) -> Result<serde_json::Value> {
    loop {
        let arguments = json!({ "thread": task, "timeout_ms": 3_000 });
        let waited = tool(client, parent, "agent_wait", arguments).await?;
        if waited["end"] != "timed_out" {
            return Ok(waited);
        }
    }
}

/// Waits through `parent`'s tools until its subagent `task` finishes, and
/// returns the finished task.
async fn wait_task(
    client: &TestClient,
    parent: ThreadId,
    task: ThreadId,
) -> Result<serde_json::Value> {
    let waited = wait_end(client, parent, task).await?;
    ensure!(waited["end"] == "done", "the task asked instead: {waited}");
    Ok(waited["task"].clone())
}

async fn send(client: &TestClient, thread: ThreadId, prompt: &str) -> Result<RunId> {
    Ok(client
        .request(&SendInput {
            thread,
            prompt: Some(Prompt::new(prompt)),
            request_id: None,
        })
        .await?
        .run)
}

async fn wait_answer(client: &TestClient, thread: ThreadId, run: RunId) -> Result<String> {
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(run),
            timeout_ms: Some(10_000),
        })
        .await?;
    match outcome.run.map(|run| run.state) {
        Some(RunState::Completed {
            answer: Some(answer),
        }) => Ok(answer),
        other => bail!("queued run did not complete with an answer: {other:?}"),
    }
}

fn attempts(path: &Path) -> Result<usize> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(contents.lines().count()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

async fn wait_for_attempts(path: &Path, expected: usize) -> Result<()> {
    let deadline = time::Instant::now() + Duration::from_secs(20);
    loop {
        let count = attempts(path)?;
        if count >= expected {
            return Ok(());
        }
        if time::Instant::now() >= deadline {
            bail!("harness attempts did not reach {expected}: {count}");
        }
        time::sleep(Duration::from_millis(25)).await;
    }
}

/// Polls a thread's state until `ready` accepts it.
async fn wait_for_state(
    client: &TestClient,
    thread: ThreadId,
    timeout: Duration,
    ready: impl Fn(&ThreadState) -> bool,
) -> Result<ThreadState> {
    let deadline = time::Instant::now() + timeout;
    loop {
        let state = client.request(&ReadThreadState { thread }).await?.state;
        if ready(&state) {
            return Ok(state);
        }
        if time::Instant::now() >= deadline {
            bail!("thread state did not reach the expected state: {state:?}");
        }
        time::sleep(Duration::from_millis(25)).await;
    }
}

fn hold_releases(root: &Path, prefix: &str, count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|index| root.join(format!("{prefix}-{index}")))
        .collect()
}

/// Waits until every held run in `releases` has started. The fixture leaves
/// `.started` files behind, so a finished run still counts.
async fn wait_started(releases: &[PathBuf]) -> Result<()> {
    let deadline = time::Instant::now() + Duration::from_secs(15);
    while !releases
        .iter()
        .all(|release| release.with_extension("started").exists())
    {
        ensure!(
            time::Instant::now() < deadline,
            "timed out waiting for every held run to start"
        );
        time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

async fn interrupted(client: &TestClient, thread: ThreadId, run: RunId) -> Result<bool> {
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(run),
            timeout_ms: Some(10_000),
        })
        .await?;
    Ok(matches!(
        outcome.run.map(|run| run.state),
        Some(RunState::Interrupted { .. })
    ))
}

/// Force two separate publishes without a message boundary or a turn end.
#[tokio::test]
async fn partial_prose_survives_a_crash_once() -> Result<()> {
    let daemon = Daemon::named("partial-prose")?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let client = connect(&mut server, &endpoint).await?;
    let thread = client.request(&LaunchThread::default()).await?.thread;
    let gate = daemon.root.path().join("prose");
    let releases = hold_releases(daemon.root.path(), "prose", 2);
    let sent = client
        .request(&SendInput {
            thread,
            prompt: Some(Prompt::new(format!("partial-prose {}", gate.display()))),
            request_id: None,
        })
        .await?;
    let wait_for_text = async |expected: &str| -> Result<EntryId> {
        loop {
            let entries = all_entries(&client, thread).await?;
            if let [(id, text)] = prose_segments(&entries).as_slice()
                && *text == expected
            {
                return Ok(*id);
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    };
    let checkpoints = time::timeout(Duration::from_secs(10), async {
        let id = wait_for_text("before ").await?;
        fs::write(&releases[0], "")?;
        ensure!(wait_for_text("before the crash").await? == id);
        Ok::<_, anyhow::Error>(id)
    })
    .await;
    server.kill().await?;
    for release in releases {
        fs::write(release, "")?;
    }
    let id = checkpoints.context("partial prose was never checkpointed")??;
    let mut restarted = daemon.spawn()?;
    let client = connect(&mut restarted, &endpoint).await?;
    ensure!(interrupted(&client, thread, sent.run).await?);
    let entries = all_entries(&client, thread).await?;
    stop(&mut restarted).await?;
    let prose = prose_segments(&entries);
    ensure!(
        prose == [(id, "before the crash")],
        "unexpected recovered prose: {prose:?}"
    );
    Ok(())
}

fn prose_segments(entries: &[Entry]) -> Vec<(EntryId, &str)> {
    entries
        .iter()
        .filter_map(|entry| {
            if let EntryData::Transcript(record) = &entry.data
                && let Body::Text(segment) = &record.body
            {
                return Some((entry.id, segment.text.as_str()));
            }
            None
        })
        .collect()
}

/// Threads run at once, while a thread's second input waits for its running
/// turn. A crash leaves the running attempts behind; restart settles them as
/// interrupted without re-running them, and the queued input then runs once.
#[tokio::test]
async fn threads_run_concurrently_and_a_crash_keeps_queued_input() -> Result<()> {
    let daemon = Daemon::named("concurrent-restart")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let releases = hold_releases(daemon.root.path(), "restart", 3);
        let mut runs = Vec::with_capacity(releases.len());
        for release in &releases {
            let thread = client.request(&LaunchThread::default()).await?.thread;
            let sent = client
                .request(&SendInput {
                    thread,
                    prompt: Some(Prompt::new(format!("hold {}", release.display()))),
                    request_id: None,
                })
                .await?;
            runs.push((thread, sent.run));
        }
        wait_started(&releases).await?;
        let (first, _) = runs[0];
        let queued = client
            .request(&SendInput {
                thread: first,
                prompt: Some(Prompt::new("after the hold")),
                request_id: None,
            })
            .await?
            .run;
        let state = client.request(&ReadThreadState { thread: first }).await?;
        ensure!(
            state.state.status == ThreadStatus::Working,
            "the held thread stopped working: {:?}",
            state.state.status
        );

        // Kill mid-turn, without a shutdown settlement, and release the
        // orphaned fixture processes so none outlives this test.
        server.kill().await?;
        server.wait().await?;
        for release in &releases {
            fs::write(release, "")?;
        }

        let mut restarted = daemon.spawn()?;
        let client = connect(&mut restarted, &endpoint).await?;
        for (thread, run) in &runs {
            ensure!(
                interrupted(&client, *thread, *run).await?,
                "a run left running by the crash was not interrupted"
            );
        }
        let answer = wait_answer(&client, first, queued).await?;
        ensure!(
            answer.contains("after the hold"),
            "the queued input did not run: {answer:?}"
        );
        stop(&mut restarted).await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("concurrent restart test timed out")??;
    Ok(())
}

/// A terminating daemon closes the connection, and a restart over the same
/// state restores the selected thread or falls back when it was deleted, and
/// continues the turn it interrupted without being asked.
#[tokio::test]
async fn daemon_restart_restores_selection() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let selected = client.request(&LaunchThread::default()).await?.thread;
        let deleted = client.request(&LaunchThread::default()).await?.thread;
        ensure!(
            complete(&client, selected, "durable").await? == "echo: durable",
            "echo ACP run did not answer before the restart"
        );
        client
            .request(&DeleteThread {
                thread: deleted,
                remove_worktree: false,
            })
            .await?;
        // A turn still running when the daemon stops.
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let run = send(&client, selected, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(25)).await;
        }
        let watches = client.restore_watches(Some(selected)).await?;
        ensure!(
            matches!(watches.thread, Some(viz_client::ConnectedThread { thread: id, .. }) if id == selected),
            "the selected thread was not watched before the restart"
        );
        let requests = client.requests();
        let wait = WaitThread {
            until: WaitUntil::Done,
            thread: selected,
            run: Some(run),
            timeout_ms: Some(60_000),
        };
        let waiting = requests.request(&wait);
        tokio::pin!(waiting);
        let list = ListThreads::default();
        // WaitThread stays pending while the harness is held. The next control
        // reply proves its request went out before shutdown.
        tokio::select! {
            biased;
            reply = &mut waiting => bail!("the held turn's wait returned before shutdown: {reply:?}"),
            reply = requests.request(&list) => { reply?; }
        }
        terminate(&mut server, &mut client).await?;
        let Err(Error::Closed(pending)) = waiting.await else {
            bail!("the pending request did not fail on disconnect");
        };
        let Err(Error::Closed(late)) = requests.request(&list).await else {
            bail!("the late request did not fail on disconnect");
        };
        ensure!(
            pending == late && !pending.is_empty(),
            "pending and late requests got different close reasons: {pending:?}, {late:?}"
        );
        drop(client);

        server = daemon.spawn()?;
        let mut client = connect(&mut server, &endpoint).await?;
        restore_after_restart(&mut client, selected, deleted).await?;
        // The harness from before the restart may still be holding.
        fs::write(&release, "")?;
        // The interrupted turn continues on its own. The fixture cannot
        // reload sessions, so the server primes a new one with the transcript
        // it persisted before the restart.
        let resumed = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: selected,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        let Some(RunState::Completed {
            answer: Some(answer),
        }) = resumed.run.clone().map(|run| run.state)
        else {
            bail!("the interrupted turn did not resume to completion: {resumed:?}");
        };
        ensure!(
            answer.contains("]\ndurable\n")
                && answer.ends_with("Continue from where you left off."),
            "the resumed turn did not continue the persisted transcript: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("daemon restart test timed out")?
}

/// A client that finds no server on this machine starts one, so opening viz
/// is all it takes after a reboot; the started server outlives the client.
#[tokio::test]
async fn a_client_starts_the_server() -> Result<()> {
    let daemon = Daemon::new()?;
    let output = viz_command()
        .arg("--config")
        .arg(&daemon.config)
        .args(["thread", "list"])
        .env(
            "PATH",
            env::var_os("PATH").context("Python 3 must be on PATH")?,
        )
        .env("HOME", daemon.root.path())
        .env("XDG_CONFIG_HOME", daemon.root.path())
        .env("XDG_STATE_HOME", daemon.root.path())
        .env("XDG_RUNTIME_DIR", daemon.root.path())
        .env("TMPDIR", daemon.root.path())
        .stdin(Stdio::null())
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "the client did not start a server: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let server = tokio::net::UnixStream::connect(&daemon.socket)
        .await
        .context("the started server stopped with its client")?;
    let pid = server
        .peer_cred()?
        .pid()
        .context("the server's pid is unknown")?;
    drop(server);
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .await?;
    ensure!(status.success(), "kill -TERM failed: {status}");
    Ok(())
}

/// Sends SIGTERM and waits for the connection to close.
async fn terminate(server: &mut Child, client: &mut TestClient) -> Result<()> {
    let pid = server.id().context("viz server has no pid")?;
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .await
        .context("signalling the viz server")?;
    ensure!(status.success(), "kill -TERM failed: {status}");
    // Updates published before shutdown may still be queued; the outer
    // timeout fails the test if the connection never closes.
    while client.recv().await.is_some() {}
    let exit = server.wait().await?;
    ensure!(
        exit.success(),
        "viz server did not shut down cleanly: {exit}"
    );
    ensure!(
        client.request(&ListThreads::default()).await.is_err(),
        "requests succeeded on a closed connection"
    );
    Ok(())
}

async fn restore_after_restart(
    client: &mut TestClient,
    selected: ThreadId,
    deleted: ThreadId,
) -> Result<()> {
    let watches = client.restore_watches(Some(selected)).await?;
    let threads = &watches.workspace.state.threads;
    ensure!(
        threads.iter().any(|summary| summary.id == selected)
            && !threads.iter().any(|summary| summary.id == deleted),
        "the restarted workspace did not keep the same threads"
    );
    let Some(viz_client::ConnectedThread {
        thread: id,
        state: snapshot,
        ..
    }) = watches.thread
    else {
        bail!("the restart did not restore the selected thread");
    };
    ensure!(
        id == selected && !snapshot.page.entries.is_empty(),
        "the restored thread lost its history"
    );

    let watches = client.restore_watches(Some(deleted)).await?;
    ensure!(
        watches.thread.is_none()
            && watches
                .workspace
                .state
                .threads
                .iter()
                .any(|summary| summary.id == selected),
        "a missing selection must restore only the workspace"
    );
    Ok(())
}

/// Runs one prompt to completion and returns the harness's answer.
async fn complete(client: &TestClient, thread: ThreadId, prompt: &str) -> Result<String> {
    let sent = client
        .request(&SendInput {
            thread,
            prompt: Some(Prompt::new(prompt)),
            request_id: None,
        })
        .await?;
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    match outcome.run.map(|run| run.state) {
        Some(RunState::Completed {
            answer: Some(answer),
        }) => Ok(answer),
        other => bail!("echo ACP run did not complete with an answer: {other:?}"),
    }
}

async fn restore_prompt(
    client: TestClient,
    endpoint: Endpoint,
    thread: ThreadId,
) -> Result<TestClient> {
    let input = SendInput {
        thread,
        prompt: Some(Prompt::new("smoke")),
        request_id: None,
    };
    let sent = client.request(&input).await?;
    drop(client);

    let mut client = TestClient::connect(&endpoint, None).await?;
    let watches = client.restore_watches(Some(thread)).await?;
    ensure!(
        watches
            .workspace
            .state
            .threads
            .iter()
            .any(|summary| summary.id == thread)
            && matches!(watches.thread, Some(viz_client::ConnectedThread { thread: id, .. }) if id == thread),
        "reconnect did not restore the workspace and selected thread"
    );
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(outcome.end == WaitEnd::Done, "echo ACP run did not finish");
    let run = outcome
        .run
        .context("server did not return the submitted run")?;
    match run.state {
        RunState::Completed {
            answer: Some(answer),
        } => {
            ensure!(answer == "echo: smoke", "unexpected ACP answer: {answer:?}");
        }
        other @ (RunState::Queued
        | RunState::Running
        | RunState::Completed { .. }
        | RunState::Failed { .. }
        | RunState::Cancelled
        | RunState::Interrupted { .. }) => {
            bail!("echo ACP run did not complete with an answer: {other:?}")
        }
    }
    Ok(client)
}

async fn permissions_auto_approve(client: &TestClient, thread: ThreadId) -> Result<()> {
    let sent = client
        .request(&SendInput {
            thread,
            prompt: Some(Prompt::new("approve")),
            request_id: None,
        })
        .await?;
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(
        matches!(outcome.run.map(|run| run.state), Some(RunState::Completed { answer: Some(answer) }) if answer == "echo: allow"),
        "the ACP harness did not receive automatic permission approval"
    );
    let state = client.request(&ReadThreadState { thread }).await?.state;
    ensure!(
        state.requests.is_empty(),
        "auto-approved permission must not leave a pending request"
    );
    Ok(())
}

fn toml_string(path: &Path) -> Result<String> {
    serde_json::to_string(path.to_str().context("fixture path must be UTF-8")?).map_err(Into::into)
}

/// A harness config line setting environment variable `name` to a new secret
/// file under `dir` holding `value`.
fn env_secret_file(dir: &Path, name: &str, value: &str) -> Result<String> {
    let path = dir.join(name);
    fs::write(&path, value)?;
    Ok(format!(
        "env.{name} = {{ file = {} }}\n",
        toml_string(&path)?
    ))
}

#[tokio::test]
async fn workspace_bootstrap_lists_large_drafts_after_restart() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, ReadDraft, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut driver = connect(&mut server, &endpoint).await?;
        let mut ids = Vec::new();
        for index in 0..3 {
            let id = DraftId::for_thread(driver.request(&LaunchThread::default()).await?.thread);
            ids.push(id);
            driver
                .request(&SaveDraft {
                    draft: Draft {
                        id,
                        prompt: Prompt::new("D".repeat(800_000)),
                        updated_at: index,
                    },
                    expected_revision: None,
                })
                .await?;
        }
        let directory = driver.watch_workspace().await?;
        ensure!(directory.state.draft_summaries.len() == ids.len());
        ensure!(
            directory
                .state
                .draft_summaries
                .iter()
                .all(|summary| summary.preview.len() < 1_000),
            "the directory lists drafts without their prompts"
        );
        drop(driver);
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let mut driver = connect(&mut server, &endpoint).await?;
        let restarted = driver.watch_workspace().await?;
        ensure!(restarted.state.draft_summaries == directory.state.draft_summaries);
        for draft in ids {
            let loaded = driver
                .request(&ReadDraft { draft })
                .await?
                .context("draft missing")?;
            ensure!(loaded.prompt.text.len() == 800_000);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("large directory and restart test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn a_reconnected_thread_matches_fresh_history_after_a_multipage_outage() -> Result<()> {
    use viz_transcript::Transcript;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(40), async {
        let mut writer = connect(&mut server, &daemon.endpoint()).await?;
        let release = daemon.root.path().join("journal-release");
        let launched = writer
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("journal {}", release.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;

        // Attach one owning session before the outage. Its reconnect baseline
        // must be bounded; older pages are fetched on demand from the daemon.
        writer.start_session(Some(thread)).await?;
        writer.wait_for_tool(thread, "before disconnect").await?;

        writer.live_client()?.close();
        writer.wait_disconnected().await?;
        fs::write(&release, "")?;
        let settled = writer
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: launched.run,
                timeout_ms: Some(20_000),
            })
            .await?;
        ensure!(
            settled
                .run
                .is_some_and(|run| run.state.status().is_settled())
        );

        // The same SessionHandle reconnects on its own and replaces the
        // transcript with a new baseline, not a replay of the old one.
        writer.wait_connected().await?;
        let reconnected = writer
            .session
            .as_ref()
            .and_then(|session| session.thread.clone())
            .context("the session lost its reconnected thread baseline")?;
        ensure!(
            reconnected.state.page.before.is_some(),
            "the reconnect baseline was not bounded; it returned full history"
        );

        let mut loaded_entries = reconnected.state.page.entries.clone();
        let mut before = reconnected.state.page.before;
        while let Some(entry) = before {
            let page = writer
                .request(&ListEntries {
                    thread,
                    anchor: EntryAnchor::Before { entry },
                    limit: Some(limits::MAX_PAGE_LIMIT),
                })
                .await?;
            loaded_entries.splice(0..0, page.entries);
            before = page.before;
        }
        let loaded = Transcript::from_entries(&loaded_entries, None);

        let mut fresh = Transcript::default();
        let mut anchor = EntryAnchor::default();
        let mut pages = Vec::new();
        loop {
            let page = writer
                .request(&ListEntries {
                    thread,
                    anchor,
                    limit: Some(limits::MAX_PAGE_LIMIT),
                })
                .await?;
            let before = page.before;
            pages.push(page);
            let Some(entry) = before else { break };
            anchor = EntryAnchor::Before { entry };
        }
        ensure!(pages.len() > 1, "the fixture did not span multiple pages");
        for page in pages.iter().rev() {
            fresh.append(&page.entries);
        }
        ensure!(
            loaded.items == fresh.items,
            "the bounded reconnect baseline plus older pages did not match a fresh fold"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("reconnected thread snapshot test timed out")??;
    stop(&mut server).await
}

fn has_tool_title(entries: &[Entry], title: &str) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.data,
            EntryData::Transcript(TranscriptEntry {
                body: Body::Tool(call),
                ..
            }) if call.title == title
        )
    })
}

/// Waits for a deleted thread's watch to reset. A state refresh, live delta,
/// or watermark may arrive before the deletion commits; only the reset
/// releases the subscription slot.
async fn deletion_reset(
    connection: &mut viz_client::Connection,
    stream: WatchGeneration,
) -> Result<()> {
    loop {
        let notification = connection
            .notifications
            .recv()
            .await
            .context("socket closed before the deletion reset")?;
        if let viz_client::protocol::Notification::ThreadDelta(delta) = notification
            && delta.stream == stream
            && matches!(delta.change, ThreadChange::Reset)
        {
            return Ok(());
        }
    }
}

#[tokio::test]
async fn deleting_a_watched_thread_releases_its_subscription_slot() -> Result<()> {
    use viz_client::protocol::Watch;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(120), async {
        let mut connection = loop {
            if let Ok(connection) = Client::connect(&daemon.endpoint(), None).await {
                break connection;
            }
            if let Some(status) = server.try_wait()? {
                bail!("viz server exited before accepting connections: {status}");
            }
            time::sleep(Duration::from_millis(25)).await;
        };
        // The server admits at most 32 thread watches. A committed deletion is
        // final for its watch, so cycling watch-delete past that cap on one
        // connection must keep working.
        for cycle in 0..33_u32 {
            let thread = connection
                .client
                .request(&LaunchThread::default())
                .await?
                .thread;
            let stream = WatchGeneration(u64::from(cycle) + 1);
            let baseline = connection.client.request(&Watch { thread, stream }).await?;
            ensure!(baseline.stream == stream);
            connection
                .client
                .request(&DeleteThread {
                    thread,
                    remove_worktree: false,
                })
                .await?;
            deletion_reset(&mut connection, stream).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("watch deletion slot test timed out")??;
    stop(&mut server).await
}

/// A real editor that advances debounce timers explicitly.
struct Editor {
    store: Store,
    core: Core,
    handle: SessionHandle,
    events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    data: DraftData,
    due: Option<DraftMsg>,
}

impl Editor {
    async fn open(daemon: &Daemon, target: Msg) -> Result<Self> {
        let endpoint = daemon.endpoint();
        let (send, events) = tokio::sync::mpsc::unbounded_channel();
        let handle = SessionHandle::start(Ok(endpoint.clone()), None, move |event| {
            if send.send(event).is_err() {
                eprintln!("draft editor closed");
            }
        });
        let mut editor = Self {
            store: Store::open(&viz_config::StateRoot::load(Some(&daemon.config))?.client())
                .await
                .map_err(anyhow::Error::from_boxed)?,
            core: Core::default(),
            handle,
            events,
            data: DraftData::default(),
            due: None,
        };
        while editor.core.online().is_none() {
            editor.follow().await?;
        }
        editor.act(target).await?;
        editor.act(Msg::Draft(Box::new(DraftMsg::Present))).await?;
        Ok(editor)
    }

    async fn act(&mut self, msg: Msg) -> Result<()> {
        let mut work = std::collections::VecDeque::from(self.core.update(msg));
        while let Some(effect) = work.pop_front() {
            let Effect::Draft(effect) = effect else {
                continue;
            };
            match effect {
                DraftEffect::Local(job) => {
                    let reply = job.run(&self.store).await;
                    work.extend(self.core.update(Msg::Draft(Box::new(reply))));
                }
                DraftEffect::Show(data) => self.data = data,
                DraftEffect::Run(job) => {
                    let reply = job.run(self.handle.live().context("editor offline")?).await;
                    work.extend(self.core.update(Msg::Draft(Box::new(reply))));
                }
                DraftEffect::Schedule { draft, ticket, .. } => {
                    self.due = Some(DraftMsg::Due(draft, ticket));
                }
                DraftEffect::Cancel(..) => self.due = None,
                DraftEffect::Failed(error) => bail!(error),
                DraftEffect::Launch(_) | DraftEffect::Exit => {}
            }
        }
        Ok(())
    }

    async fn submit(&mut self, client: &Client) -> Result<()> {
        let mut effects = self
            .core
            .update(Msg::Submission(SubmissionMsg::Submit(Some(Box::default()))));
        while let Some(effect) = effects.pop() {
            if let Effect::Draft(DraftEffect::Local(job)) = effect {
                let reply = job.run(&self.store).await;
                effects.extend(self.core.update(Msg::Draft(Box::new(reply))));
            } else if let Effect::Submission(SubmissionEffect::Run(job)) = effect {
                return self.act(Msg::Submission(job.run(client).await)).await;
            } else if let Effect::Draft(DraftEffect::Failed(error)) = effect {
                bail!(error);
            }
        }
        bail!("no launch issued")
    }

    async fn type_text(&mut self, text: &str) -> Result<()> {
        self.data.text = text.to_owned();
        self.act(Msg::Draft(Box::new(DraftMsg::Edit(Edit {
            data: self.data.clone(),
            launch: self.core.thread().is_none().then(Box::default),
            now: unix_ms(),
            surface: if self.core.online().is_none() {
                viz_client::commands::Surface::TuiSlash
            } else {
                viz_client::commands::Surface::DesktopSlash
            },
        }))))
        .await
    }

    async fn type_and_save(&mut self, text: &str) -> Result<()> {
        self.type_text(text).await?;
        let due = self.due.take().context("missing debounce")?;
        self.act(Msg::Draft(Box::new(due))).await
    }

    async fn follow(&mut self) -> Result<()> {
        let event = self.events.recv().await.context("editor disconnected")?;
        self.act(Msg::Session(Box::new(event))).await
    }

    async fn shows(&mut self, text: &str) -> Result<()> {
        while self.data.text != text {
            self.follow().await?;
        }
        Ok(())
    }
}

async fn drop_launch_reply(
    listener: tokio::net::UnixListener,
    upstream: viz_config::SocketPath,
) -> Result<ThreadId> {
    let (mut client, _) = listener.accept().await?;
    let mut server = tokio::net::UnixStream::connect(upstream).await?;
    loop {
        let frame = read_raw_frame(&mut client)
            .await?
            .context("missing request")?;
        let request = decode::<RequestFrame>(&frame)?;
        write_raw_frame(&mut server, &frame).await?;
        let reply = read_raw_frame(&mut server)
            .await?
            .context("missing response")?;
        if request.method == LaunchThread::NAME {
            let ServerFrame::Response(response) = decode::<ServerFrame>(&reply)? else {
                bail!("no launch response")
            };
            ensure!(response.id == request.id);
            let payload = response
                .result
                .map_err(|error| anyhow::anyhow!("{error:?}"))?;
            return Ok::<_, anyhow::Error>(decode::<Launched>(&payload.0)?.thread);
        }
        write_raw_frame(&mut client, &reply).await?;
    }
}

/// A dedicated launch connection forwards the handshake and drops the
/// successful reply before the submitting client can observe it.
#[tokio::test]
async fn offline_launch_survives_a_lost_reply_and_a_newer_edit() -> Result<()> {
    use viz_client::protocol::DraftId;
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let id = DraftId::new();
        let mut tui = Editor::open(&daemon, Msg::Launch(id)).await?;
        stop(&mut server).await?;
        while tui.core.online().is_some() {
            tui.follow().await?;
        }
        let file = viz_client::draft::DraftAttachment::new(
            "note.txt".into(),
            "text/plain".into(),
            "hello".into(),
        );
        tui.data.attachments.push(file.clone());
        tui.type_and_save("launch once").await?;
        drop(tui);
        server = daemon.spawn()?;
        let mut desktop = Editor::open(&daemon, Msg::Launch(id)).await?;
        ensure!(desktop.data.text == "launch once");
        ensure!(desktop.data.attachments == [file]);
        let socket = daemon.root.path().join("drop.sock");
        let listener = tokio::net::UnixListener::bind(&socket)?;
        let upstream = daemon.socket.clone();
        let bridge = tokio::spawn(drop_launch_reply(listener, upstream));
        let connection =
            Client::connect(&Endpoint::Unix(viz_config::SocketPath::new(socket)?), None).await?;
        desktop.submit(&connection.client).await?;
        let thread = bridge.await??;
        ensure!(desktop.core.thread().is_none());
        desktop.type_and_save("keep this newer edit").await?;
        drop(desktop);
        let resume = DraftMsg::Resume {
            project: None,
            fresh: DraftId::new(),
            overrides: Box::default(),
        };
        let mut retry = Editor::open(&daemon, Msg::Draft(Box::new(resume))).await?;
        ensure!(retry.core.drafts().open_id() == Some(id));
        ensure!(retry.data.text == "keep this newer edit" && retry.core.retry_launch());
        let live = retry.handle.live().context("no retry connection")?;
        retry.submit(&live.client).await?;
        let threads = live.client.request(&ListThreads::default()).await?.threads;
        ensure!(
            threads.len() == 1,
            "retry launched {} threads",
            threads.len()
        );
        ensure!(retry.core.thread() == Some(thread));
        let reopened = Editor::open(&daemon, Msg::Launch(id)).await?;
        ensure!(reopened.data.text == "keep this newer edit" && !reopened.core.retry_launch());
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("offline launch timed out")??;
    stop(&mut server).await
}

/// A rename's optimistic edit clears as soon as the revision its
/// acknowledgment names arrives, even when the rename is the last write and
/// its final record belongs to the watched thread rather than the workspace.
#[tokio::test]
async fn an_acknowledged_rename_clears_without_later_writes() -> Result<()> {
    use viz_client::{
        Ticket,
        workspace::{Edit, WorkspaceReplica},
    };

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(10), async {
        let mut client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client
            .request(&LaunchThread {
                title: Some("Named".into()),
                ..LaunchThread::default()
            })
            .await?
            .thread;
        // A finished turn leaves the thread with no background writes that
        // could advance the revision on the rename's behalf.
        complete(&client, thread, "settle").await?;
        client.watch_thread(thread).await?;
        let baseline = client.watch_workspace().await?;
        let mut replica = WorkspaceReplica::from_snapshot(baseline.seq, baseline.state);
        // Clearing the title hands naming back to the prompt, with no
        // follow-up write to the harness. The optimistic title differs from
        // the one the server derives, so the summary shows which one the
        // replica holds.
        let ticket = Ticket::default().next();
        replica.hold_thread_edit(ticket, thread, Edit::Title("Optimistic".into()));
        let reply = client
            .live_client()?
            .request_revisioned(&UpdateThread {
                thread,
                title: Patch::Clear,
                project: Patch::Keep,
            })
            .await?;
        replica.acknowledge_thread_edit(ticket, reply.rev);
        while replica.rev() < reply.rev {
            let change = client.recv().await.context("the session ended")?;
            if let Change::Workspace { seq, changes } = change {
                replica.apply_batch(seq, changes);
            }
        }
        let title = &replica
            .summary(thread)
            .context("the thread vanished")?
            .title;
        ensure!(
            title == "settle",
            "the acknowledged rename stayed pending as {title:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("rename acknowledgment test timed out")?
}

/// Two editors of one draft see each other's saves; an editor holding
/// unsaved text keeps it; a reopened editor loads the last save.
#[tokio::test]
async fn two_editors_follow_one_draft() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let id = viz_client::protocol::DraftId::for_thread(thread);
        let mut tui = Editor::open(&daemon, Msg::Open(thread)).await?;
        let mut desktop = Editor::open(&daemon, Msg::Open(thread)).await?;

        tui.type_and_save("plan the release").await?;
        desktop.shows("plan the release").await?;

        desktop
            .type_and_save("plan the release, then tag it")
            .await?;
        tui.shows("plan the release, then tag it").await?;

        // Unsaved text outlives a newer save from elsewhere, then wins.
        tui.type_text("typed, not yet saved").await?;
        desktop.type_and_save("saved elsewhere meanwhile").await?;
        while tui
            .core
            .workspace()
            .draft_summary(id)
            .is_none_or(|summary| summary.revision < 3)
        {
            tui.follow().await?;
        }
        ensure!(tui.data.text == "typed, not yet saved");
        tui.type_and_save("typed, now saved").await?;
        desktop.shows("typed, now saved").await?;

        let reopened = Editor::open(&daemon, Msg::Open(thread)).await?;
        ensure!(reopened.data.text == "typed, now saved");
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("shared draft test timed out")??;
    stop(&mut server).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notification_overflow_reconnects_to_the_latest_workspace_state() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftWritten, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(40), async {
        let endpoint = daemon.endpoint();
        let writer = connect(&mut server, &endpoint).await?;
        let (mut session, gate) = SlowSession::start(&endpoint, None);
        session.wait_connected().await?;

        let id = DraftId::for_thread(writer.request(&LaunchThread::default()).await?.thread);
        let mut latest = 0;
        let mut revision = None;
        for updated_at in 1..=1100 {
            let Ok(DraftWritten::Saved { revision: saved }) = writer
                .request(&SaveDraft {
                    draft: Draft {
                        id,
                        prompt: Prompt::new(format!("draft {updated_at}")),
                        updated_at,
                    },
                    expected_revision: revision,
                })
                .await
            else {
                break;
            };
            revision = Some(saved);
            latest = updated_at;
        }
        ensure!(latest > 0, "no draft save was acknowledged");
        gate.store(true, Ordering::Release);

        let resumed = session.wait_connected().await?;
        let SessionEvent::Connected { workspace, .. } = resumed else {
            bail!("the automatic reconnect did not publish Connected");
        };
        // A save committed just before the overflow may have lost its reply, so
        // the baseline can be newer than the last acknowledged draft.
        ensure!(
            workspace
                .state
                .draft_summaries
                .iter()
                .any(|draft| draft.id == id && draft.updated_at >= latest),
            "the automatic reconnect baseline did not contain the latest draft"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("notification overflow test timed out")??;
    stop(&mut server).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notification_overflow_closes_the_connection_and_reconnect_rebaselines() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let writer = connect(&mut server, &endpoint).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let (mut session, gate) = SlowSession::start(&endpoint, Some(thread));
        session.wait_connected().await?;

        // The session callback is stalled, so its inbox overflows while this
        // separate connection keeps committing thread updates.
        let mut latest = 0;
        for title in 0..1100_u32 {
            if writer
                .request(&UpdateThread {
                    thread,
                    title: Patch::Set(format!("title {title}")),
                    project: Patch::Keep,
                })
                .await
                .is_err()
            {
                break;
            }
            latest = title;
        }
        ensure!(latest > 0, "no thread update was acknowledged");
        gate.store(true, Ordering::Release);

        let resumed = session.wait_connected().await?;
        let SessionEvent::Connected {
            workspace,
            thread: Some(baseline),
            ..
        } = resumed
        else {
            bail!("the reconnect did not return the selected thread baseline");
        };
        ensure!(
            baseline.thread == thread,
            "the reconnect baseline covered a different thread"
        );
        let title = workspace
            .state
            .threads
            .iter()
            .find(|summary| summary.id == thread)
            .map(|summary| summary.title.as_str())
            .context("the reconnect baseline lost the selected thread summary")?;
        let observed = title
            .strip_prefix("title ")
            .and_then(|value| value.parse::<u32>().ok())
            .context("the reconnect baseline carried a stale title")?;
        ensure!(
            observed >= latest,
            "the reconnect baseline preceded the last acknowledged update"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("thread notification overflow test timed out")??;
    stop(&mut server).await
}

/// A workspace baseline whose pinned subscription overflows between two real
/// pages makes the production session reconnect, and the replica it settles
/// on equals a fresh one, revision included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_baseline_overflowing_between_pages_reconnects_to_a_fresh_replica() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftWritten, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(40), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        for index in 0..34 {
            let path = daemon.root.path().join(format!("project-{index}"));
            fs::create_dir(&path)?;
            writer
                .request(&CreateProject {
                    path: path.to_str().context("non-UTF-8 fixture path")?.to_owned(),
                    name: Some(format!("{index}{}", "P".repeat(90_000))),
                })
                .await?;
        }

        let PageHold {
            endpoint,
            held,
            release,
        } = PageHold::start(
            daemon.root.path().join("paging.sock"),
            daemon.socket.as_path().to_owned(),
        )?;
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let _session = SessionHandle::start(Ok(endpoint), None, move |event| {
            if events.send(event).is_err() {
                eprintln!("a session event arrived after the test stopped reading");
            }
        });

        held.await
            .context("the session never asked for a second baseline page")?;
        let draft = DraftId::for_thread(writer.request(&LaunchThread::default()).await?.thread);
        let mut revision = None;
        for updated_at in 1..=300 {
            let saved = writer
                .request(&SaveDraft {
                    draft: Draft {
                        id: draft,
                        prompt: Prompt::new(format!("draft {updated_at}")),
                        updated_at,
                    },
                    expected_revision: revision,
                })
                .await?;
            let DraftWritten::Saved { revision: saved } = saved else {
                bail!("an uncontended draft save conflicted");
            };
            revision = Some(saved);
        }
        ensure!(release.send(()).is_ok(), "the paging proxy stopped");

        let mut overflowed = false;
        let resumed = loop {
            match received
                .recv()
                .await
                .context("the session ended before reconnecting")?
            {
                SessionEvent::Disconnected { was_connected, .. } => {
                    ensure!(!was_connected, "the overflowed baseline was published");
                    overflowed = true;
                }
                SessionEvent::Connected { workspace, .. } => break workspace,
                SessionEvent::Fatal(detail) => bail!("the session failed: {detail}"),
                SessionEvent::Endpoint(_)
                | SessionEvent::Change { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        };
        ensure!(
            overflowed,
            "the session published a baseline that overflowed"
        );

        let mut fresh = TestClient::connect(&daemon.endpoint(), None).await?;
        let fresh = fresh.watch_workspace().await?;
        ensure!(
            resumed == fresh,
            "the reconnected replica differs from a fresh baseline"
        );
        ensure!(
            resumed
                .state
                .draft_summaries
                .iter()
                .any(|summary| summary.id == draft && summary.updated_at == 300),
            "the reconnected replica lost the last draft save"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("baseline overflow test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn workspace_pages_share_a_revision_and_buffer_concurrent_changes() -> Result<()> {
    use viz_client::protocol::{WatchGeneration, WatchWorkspace, WorkspaceChange};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(20), async {
        let mut driver = connect(&mut server, &daemon.endpoint()).await?;
        let mut projects = Vec::new();
        for index in 0..34 {
            let path = daemon.root.path().join(format!("project-{index}"));
            fs::create_dir(&path)?;
            let path = path.to_str().context("non-UTF-8 fixture path")?.to_owned();
            driver.request(&CreateProject {
                path: path.clone(), name: Some(format!("{index}{}", "P".repeat(90_000))),
            }).await?;
            projects.push(path);
        }
        let watch = WatchWorkspace { stream: WatchGeneration(11), next: false };
        let viz_client::protocol::DirectoryPage { seq, mut state, mut more } = driver.request(&watch).await?;
        ensure!(more, "fixture should span directory pages");
        let changed = projects.last().context("missing last project")?.clone();
        driver.request(&RenameProject { project: changed.clone(), name: "renamed".into() }).await?;
        while more {
            let viz_client::protocol::DirectoryPage { seq: next_seq, state: next, more: continues } =
                driver.request(&WatchWorkspace { next: true, ..watch }).await?;
            ensure!(seq == next_seq);
            state.extend(next);
            more = continues;
        }
        ensure!(state.len() == projects.len());
        ensure!(state.iter().any(|change| matches!(change,
            WorkspaceChange::ProjectUpsert { project } if project.path == changed && project.name.starts_with('3')
        )));
        let delta = loop {
            let note = time::timeout(Duration::from_secs(5), driver.connection.notifications.recv())
                .await
                .context("timed out waiting for the buffered rename after the final baseline page")?
                .context("connection closed before the buffered rename arrived")?;
            if let viz_client::protocol::Notification::WorkspaceDelta(delta) = note {
                break delta;
            }
        };
        ensure!(delta.base == seq && delta.seq > seq);
        ensure!(delta.change.iter().any(|change| matches!(change,
            WorkspaceChange::ProjectUpsert { project } if project.path == changed && project.name == "renamed"
        )));
        Ok::<_, anyhow::Error>(())
    }).await.context("directory paging test timed out")??;
    stop(&mut server).await
}

fn big_tool(entry: &TranscriptEntry) -> Option<&ToolCall> {
    let Body::Tool(tool) = &entry.body else {
        return None;
    };
    (tool.id == "big-tool").then_some(tool)
}

fn big_tool_entry(entries: &[Entry]) -> Option<&Entry> {
    entries.iter().find(|entry| {
        let EntryData::Transcript(transcript) = &entry.data else {
            return false;
        };
        big_tool(transcript).is_some()
    })
}

fn live_big_tool(live: Option<&LiveTurn>) -> Option<ToolCall> {
    live?.entries.iter().find_map(big_tool).cloned()
}

async fn committed_big_tool(viewer: &mut TestClient) -> Result<Entry> {
    loop {
        let change = time::timeout(Duration::from_secs(10), viewer.recv())
            .await
            .context("the committed big tool was dropped")?
            .context("viewer closed before the committed big tool")?;
        if let Change::Thread {
            change: ThreadChange::Upsert(entries),
            ..
        } = change
            && let Some(entry) = big_tool_entry(&entries)
        {
            return Ok(entry.clone());
        }
    }
}

fn assert_bounded_big_tool(entry: &Entry) -> Result<()> {
    ensure!(
        entry.full.is_some(),
        "big tool lost its full-payload marker"
    );
    ensure!(
        serde_json::to_vec(entry)?.len() <= limits::ENTRY_WIRE_BUDGET,
        "big tool exceeded the whole-entry wire budget"
    );
    Ok(())
}

async fn all_entries(writer: &TestClient, thread: ThreadId) -> Result<Vec<Entry>> {
    let mut anchor = EntryAnchor::default();
    let mut entries = Vec::new();
    loop {
        let page = writer
            .request(&ListEntries {
                thread,
                anchor,
                limit: Some(limits::MAX_PAGE_LIMIT),
            })
            .await?;
        let before = page.before;
        entries.extend(page.entries);
        let Some(entry) = before else {
            return Ok(entries);
        };
        anchor = EntryAnchor::Before { entry };
    }
}

fn meta_tool_entry(entries: &[Entry]) -> Option<&Entry> {
    entries.iter().find(|entry| {
        let EntryData::Transcript(transcript) = &entry.data else {
            return false;
        };
        matches!(&transcript.body, Body::Tool(tool) if tool.id == "meta-tool")
    })
}

#[tokio::test]
async fn opaque_tool_metadata_keeps_the_tool_hydratable() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let Some(Change::ThreadSnapshot { .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline");
        };
        let run = send(&writer, thread, "meta-tool").await?;

        let committed = loop {
            let change = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("the committed metadata tool was dropped")?
                .context("viewer closed before the metadata tool")?;
            if let Change::Thread {
                change: ThreadChange::Upsert(entries),
                ..
            } = change
                && let Some(entry) = meta_tool_entry(&entries)
            {
                break entry.clone();
            }
        };
        ensure!(
            committed.full.is_some(),
            "the projected metadata tool lost its full-payload marker"
        );
        ensure!(
            serde_json::to_vec(&committed)?.len() <= limits::ENTRY_WIRE_BUDGET,
            "the committed metadata tool exceeded the entry budget"
        );
        let EntryData::Transcript(transcript) = &committed.data else {
            bail!("the metadata tool was not a transcript entry");
        };
        let Body::Tool(tool) = &transcript.body else {
            bail!("the fallback replaced the metadata tool with another body");
        };
        ensure!(
            tool.id == "meta-tool" && tool.title == "Metadata tool",
            "the projected tool lost its identity"
        );

        let requests = writer.requests();
        let (rev, entry_data) = viz_client::content::entry_revisioned(
            &requests,
            thread,
            committed.id,
            16 * 1024 * 1024,
        )
        .await?;
        ensure!(
            rev == committed.rev,
            "hydrated revision {rev} did not match {}",
            committed.rev
        );
        let EntryData::Transcript(transcript) = entry_data else {
            bail!("hydrated metadata tool had the wrong kind");
        };
        let Body::Tool(tool) = transcript.body else {
            bail!("hydrated metadata tool had the wrong body");
        };
        ensure!(
            tool.meta
                .as_ref()
                .and_then(|meta| meta.get("blob"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|blob| blob.len() == 300_000),
            "hydration did not restore the opaque tool metadata"
        );
        ensure!(
            wait_answer(&writer, thread, run).await? == "echo: meta-tool",
            "the harness did not finish the metadata tool turn"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("metadata tool test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn oversized_tool_is_bounded_in_live_updates_and_history() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(60), async {
        let release = daemon.root.path().join("big-tool-release");
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let launched = writer
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("big-tool {}", release.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let Some(Change::ThreadSnapshot { state, .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline");
        };
        let mut live = live_big_tool(state.state.live.as_ref());
        while live.is_none() {
            let incoming = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("live big tool was dropped before delivery")?
                .context("viewer closed before the live big tool")?;
            let Change::Thread {
                change: ThreadChange::Live(delta),
                ..
            } = incoming
            else {
                continue;
            };
            live = delta.upsert.iter().find_map(big_tool).cloned();
        }
        let live = live.context("live big tool was not projected")?;
        ensure!(
            live.title.len() <= limits::ENTRY_WIRE_BUDGET,
            "live tool title was not projected: {} bytes",
            live.title.len()
        );

        fs::write(&release, "")?;
        let settled = writer
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: launched.run,
                timeout_ms: Some(20_000),
            })
            .await?;
        ensure!(
            settled
                .run
                .is_some_and(|run| run.state.status().is_settled()),
            "big tool run did not settle"
        );

        let committed = committed_big_tool(&mut viewer).await?;
        assert_bounded_big_tool(&committed)?;

        let fresh = all_entries(&writer, thread).await?;
        let entry = big_tool_entry(&fresh).context("fresh history did not carry the big tool")?;
        assert_bounded_big_tool(entry)?;

        let requests = writer.requests();
        let (rev, entry_data) =
            viz_client::content::entry_revisioned(&requests, thread, entry.id, 16 * 1024 * 1024)
                .await?;
        ensure!(
            rev == entry.rev,
            "hydrated revision {rev} did not match {}",
            entry.rev
        );
        let EntryData::Transcript(transcript) = entry_data else {
            bail!("hydrated big tool had the wrong kind");
        };
        let Body::Tool(tool) = transcript.body else {
            bail!("hydrated big tool had the wrong body");
        };
        ensure!(
            tool.title.len() == 2 * 1024 * 1024,
            "hydrated title was {} bytes",
            tool.title.len()
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("oversized tool test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn plan_removed_clears_plan_in_transcript() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("plan-remove")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(
            wait_answer(&client, launched.thread, run).await? == "echo: plan-remove",
            "plan-remove turn did not settle"
        );
        let entries = all_entries(&client, launched.thread).await?;
        let transcript = viz_transcript::Transcript::from_entries(&entries, None);
        let plans: Vec<_> = transcript
            .items
            .iter()
            .filter_map(|item| {
                if let viz_transcript::TimelineItem::Plan(plan) = item {
                    Some(plan)
                } else {
                    None
                }
            })
            .collect();
        ensure!(
            plans.len() == 1 && plans[0].id.as_deref() == Some("plan-2"),
            "expected plan-1 to be removed and plan-2 to remain, got {plans:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("plan_removed test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn additional_directories_persisted_and_passed_to_harness() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let relative_err = client
            .request(&LaunchThread {
                additional_directories: vec!["relative/dir".into()],
                ..LaunchThread::default()
            })
            .await;
        ensure!(
            relative_err.is_err(),
            "relative additional_directories should be rejected"
        );

        let dir_a = daemon.root.path().join("extra-a");
        let dir_b = daemon.root.path().join("extra-b");
        fs::create_dir(&dir_a)?;
        fs::create_dir(&dir_b)?;
        let expected = vec![
            dir_a.to_str().context("utf8 dir_a")?.to_owned(),
            dir_b.to_str().context("utf8 dir_b")?.to_owned(),
        ];

        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("inspect-prompt")),
                additional_directories: expected.clone(),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        let answer = wait_answer(&client, launched.thread, run).await?;
        let payload: serde_json::Value =
            serde_json::from_str(answer.strip_prefix("echo: ").context("echo prefix")?)?;
        let seen: Vec<String> = serde_json::from_value(payload["additionalDirectories"].clone())?;
        ensure!(
            seen == expected,
            "harness received {seen:?}, expected {expected:?}"
        );

        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            state.additional_directories == expected,
            "state additional_directories was {:?}",
            state.additional_directories
        );

        // Also verify `viz thread new --add-dir` via the CLI.
        let cli_out = daemon
            .cli(&[
                "thread",
                "new",
                "--add-dir",
                &expected[0],
                "--add-dir",
                &expected[1],
                "--json",
            ])
            .await?;
        let created: serde_json::Value = serde_json::from_str(&cli_out)?;
        let cli_thread: ThreadId = serde_json::from_value(created["thread"].clone())?;
        let cli_state = client
            .request(&ReadThreadState { thread: cli_thread })
            .await?
            .state;
        ensure!(cli_state.additional_directories == expected);
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("additional_directories test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn audio_capability_speed_option_and_agent_info_exposed() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("hello")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        wait_answer(&client, launched.thread, run).await?;

        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            state.attachments.images && state.attachments.audio,
            "expected images and audio capabilities, got {:?}",
            state.attachments
        );
        ensure!(state.can_fork, "expected can_fork to be true");
        let speed_option = state
            .options
            .iter()
            .find(|option| option.role() == OptionRole::Speed)
            .context("missing Speed config option")?;
        ensure!(
            speed_option.id == "speed"
                && speed_option.value() == OptionValue::Select("standard".into()),
            "unexpected speed option: {speed_option:?}"
        );

        client
            .request(&ConfigureThread {
                thread: launched.thread,
                harness: None,
                changes: vec![OptionChange {
                    option: "speed".into(),
                    value: OptionValue::Select("fast".into()),
                }],
            })
            .await?;
        let updated = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            updated
                .options
                .iter()
                .find(|option| option.role() == OptionRole::Speed)
                .is_some_and(|option| option.value() == OptionValue::Select("fast".into())),
            "speed option did not update to fast"
        );

        let fresh = TestClient::connect(&daemon.endpoint(), None).await?;
        let harnesses = &fresh.hello().harnesses;
        let echo = harnesses
            .iter()
            .find(|harness| harness.id == "echo")
            .context("missing echo harness")?;
        let info = echo
            .agent_info
            .as_ref()
            .context("expected agent_info on harness")?;
        ensure!(
            info.name == "viz-echo"
                && info.version == "1"
                && info.title.as_deref() == Some("Viz Echo"),
            "unexpected agent_info: {info:?}"
        );

        let cli_text = daemon.cli(&["harness", "list"]).await?;
        ensure!(
            cli_text.contains("[Viz Echo 1]"),
            "viz harness list did not display agent_info: {cli_text}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("audio/speed/agent_info test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn session_notice_broadcast_live_and_never_persisted_to_entries() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let release = daemon.root.path().join("notice-release");
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let launched = writer
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("notice-hold {}", release.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;

        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let _ = viewer.watch_thread(thread).await?;

        let started = PathBuf::from(format!("{}.started", release.display()));
        wait_file(&started).await?;
        fs::write(&release, "")?;

        let notice = loop {
            let change = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("timed out waiting for live notice")?
                .context("viewer closed before live notice")?;
            if let Change::Thread {
                change: ThreadChange::Notice(notice),
                ..
            } = change
            {
                break notice;
            }
        };
        ensure!(
            notice.severity == viz_client::protocol::NoticeSeverity::Warning
                && notice.title == "Rate headroom low"
                && notice.description.as_deref() == Some("Switching to slower tier soon"),
            "unexpected live notice: {notice:?}"
        );

        let run = launched.run.context("expected run")?;
        wait_answer(&writer, thread, run).await?;
        let entries = all_entries(&writer, thread).await?;
        let raw_entries = serde_json::to_string(&entries)?;
        ensure!(
            !raw_entries.contains("Rate headroom low"),
            "notice must never be persisted to entries"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("session notice test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn url_elicitation_accept_decline_and_complete_withdrawal() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;

        // 1. Accept URL elicitation.
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("url-elicit")),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let request = wait_pending_request(&client, thread).await?;
        let RequestBodyView::Inline(RequestBody::Url {
            message,
            url,
            elicitation_id,
        }) = &request.body
        else {
            bail!("expected inline RequestBody::Url, got {:?}", request.body);
        };
        ensure!(
            message == "Complete sign-in in your browser"
                && url == "https://example.com/auth"
                && elicitation_id == "elic-url-1"
        );
        client
            .request(&AnswerRequest {
                thread,
                request: request.id,
                answer: RequestAnswer::Accept {
                    fields: BTreeMap::new(),
                },
                on_behalf_of: None,
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(
            wait_answer(&client, thread, run).await? == "echo: url-elicit accept",
            "URL elicitation accept did not reach harness"
        );

        // 2. Decline URL elicitation.
        let sent = client
            .request(&SendInput {
                thread,
                prompt: Some(Prompt::new("url-elicit")),
                request_id: None,
            })
            .await?;
        let request = wait_pending_request(&client, thread).await?;
        client
            .request(&AnswerRequest {
                thread,
                request: request.id,
                answer: RequestAnswer::Decline,
                on_behalf_of: None,
            })
            .await?;
        ensure!(
            wait_answer(&client, thread, sent.run).await? == "echo: url-elicit decline",
            "URL elicitation decline did not reach harness"
        );

        // 3. Out-of-band `elicitation/complete` withdraws pending URL
        //    elicitation.
        let release = daemon.root.path().join("url-complete-release");
        let sent = client
            .request(&SendInput {
                thread,
                prompt: Some(Prompt::new(format!(
                    "url-elicit-complete {}",
                    release.display()
                ))),
                request_id: None,
            })
            .await?;
        let _pending = wait_pending_request(&client, thread).await?;
        let started = PathBuf::from(format!("{}.started", release.display()));
        wait_file(&started).await?;
        fs::write(&release, "")?;
        ensure!(
            wait_answer(&client, thread, sent.run).await? == "echo: url-complete cancel",
            "elicitation/complete did not cancel the pending URL elicitation"
        );
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.requests.is_empty(),
            "completed URL elicitation was not withdrawn from pending requests"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("url elicitation test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn embedded_context_embeds_small_files_and_attachments_and_falls_back_when_oversized()
-> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let project = daemon.root.path().join("embed-proj");
        fs::create_dir(&project)?;
        fs::write(project.join("small.txt"), "hello embedded world")?;
        fs::write(project.join("large.txt"), "L".repeat(300 * 1024))?;
        let project_path = project.to_str().context("utf8 project")?.to_owned();
        client
            .request(&CreateProject {
                path: project_path.clone(),
                name: Some("embed-proj".into()),
            })
            .await?;

        let small_txt_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "note.txt".into(),
                mime: "text/plain".into(),
                data: WireBytes(b"attached text".to_vec()),
            })
            .await?;
        let small_bin_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "data.bin".into(),
                mime: "application/octet-stream".into(),
                data: WireBytes(vec![0, 1, 2, 255]),
            })
            .await?;
        let large_txt_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "huge.txt".into(),
                mime: "text/plain".into(),
                data: WireBytes(vec![b'x'; 300 * 1024]),
            })
            .await?;
        let audio_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "clip.wav".into(),
                mime: "audio/wav".into(),
                data: WireBytes(b"RIFF\x00\x00\x00\x00WAVE".to_vec()),
            })
            .await?;

        let mut prompt = Prompt::new("inspect-prompt ");
        prompt.append_reference(
            "small.txt",
            PromptRef::File {
                path: "small.txt".into(),
                directory: false,
            },
        );
        prompt.append_reference(
            "large.txt",
            PromptRef::File {
                path: "large.txt".into(),
                directory: false,
            },
        );
        prompt.append_reference(
            "note.txt",
            PromptRef::Attachment {
                id: small_txt_blob.reference.blob,
                name: "note.txt".into(),
                mime: "text/plain".into(),
            },
        );
        prompt.append_reference(
            "data.bin",
            PromptRef::Attachment {
                id: small_bin_blob.reference.blob,
                name: "data.bin".into(),
                mime: "application/octet-stream".into(),
            },
        );
        prompt.append_reference(
            "huge.txt",
            PromptRef::Attachment {
                id: large_txt_blob.reference.blob,
                name: "huge.txt".into(),
                mime: "text/plain".into(),
            },
        );
        prompt.append_reference(
            "clip.wav",
            PromptRef::Attachment {
                id: audio_blob.reference.blob,
                name: "clip.wav".into(),
                mime: "audio/wav".into(),
            },
        );

        let launched = client
            .request(&LaunchThread {
                placement: Placement {
                    project: Some(project_path),
                    ..Placement::default()
                },
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        let answer = wait_answer(&client, launched.thread, run).await?;
        let payload: serde_json::Value =
            serde_json::from_str(answer.strip_prefix("echo: ").context("echo prefix")?)?;
        let blocks = payload["blocks"]
            .as_array()
            .context("expected blocks array")?;

        ensure!(
            blocks.iter().any(|block| block["type"] == "resource"
                && block["text"] == "hello embedded world"),
            "small.txt was not embedded as text resource: {blocks:?}"
        );
        ensure!(
            blocks
                .iter()
                .any(|block| block["type"] == "resource_link" && block["name"] == "large.txt"),
            "large.txt did not fall back to resource_link: {blocks:?}"
        );
        ensure!(
            blocks
                .iter()
                .any(|block| block["type"] == "resource" && block["text"] == "attached text"),
            "note.txt attachment was not embedded as text resource: {blocks:?}"
        );
        ensure!(
            blocks.iter().any(|block| block["type"] == "resource"
                && block["hasBlob"] == true
                && block["mimeType"] == "application/octet-stream"),
            "data.bin attachment was not embedded as blob resource: {blocks:?}"
        );
        ensure!(
            blocks
                .iter()
                .any(|block| block["type"] == "resource_link" && block["name"] == "huge.txt"),
            "huge.txt attachment did not fall back to resource_link: {blocks:?}"
        );
        ensure!(
            blocks.iter().any(|block| block["type"] == "audio"
                && block["mimeType"] == "audio/wav"
                && block["hasData"] == true),
            "clip.wav was not sent as inline audio content block: {blocks:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("embedded_context test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn thread_fork_native_session_fork_and_handoff_fallback() -> Result<()> {
    // Part A: Native `session/fork` when advertised.
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let extra = daemon.root.path().join("fork-extra");
        fs::create_dir(&extra)?;
        let extra_str = extra.to_str().context("utf8 extra")?.to_owned();
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("remember alpha")),
                additional_directories: vec![extra_str.clone()],
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(wait_answer(&client, launched.thread, run).await? == "echo: remember alpha");

        // Fork via `viz thread fork` CLI to verify both CLI and RPC end-to-end.
        let cli_out = daemon
            .cli(&[
                "thread",
                "fork",
                &launched.thread.to_string(),
                "--title",
                "Forked branch",
                "--json",
            ])
            .await?;
        let forked_json: serde_json::Value = serde_json::from_str(&cli_out)?;
        let forked_thread: ThreadId = serde_json::from_value(forked_json["thread"].clone())?;
        ensure!(forked_thread != launched.thread);

        let forked_entries = all_entries(&client, forked_thread).await?;
        ensure!(
            serde_json::to_string(&forked_entries)?.contains("remember alpha"),
            "forked thread did not clone source transcript history"
        );
        let forked_state = client
            .request(&ReadThreadState {
                thread: forked_thread,
            })
            .await?
            .state;
        ensure!(forked_state.additional_directories == vec![extra_str]);

        let sent = client
            .request(&SendInput {
                thread: forked_thread,
                prompt: Some(Prompt::new("session-id")),
                request_id: None,
            })
            .await?;
        let answer = wait_answer(&client, forked_thread, sent.run).await?;
        ensure!(
            answer.starts_with("echo: session=fork-"),
            "expected forked thread to restore native forked session, got {answer:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("native session/fork test timed out")??;
    stop(&mut server).await?;

    // Part B: Handoff fallback when `session/fork` is not supported.
    let secrets = tempfile::tempdir()?;
    let harness = env_secret_file(secrets.path(), "ECHO_ACP_NO_FORK", "1")?;
    let no_fork = Daemon::configured("no-fork", "", &harness)?;
    let mut server = no_fork.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &no_fork.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("remember beta")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(wait_answer(&client, launched.thread, run).await? == "echo: remember beta");
        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(!state.can_fork, "can_fork should be false when disabled");

        let forked = client
            .request(&viz_client::protocol::ForkThread {
                thread: launched.thread,
                title: Some("Fallback fork".into()),
            })
            .await?;
        let sent = client
            .request(&SendInput {
                thread: forked.thread,
                prompt: Some(Prompt::new("after fork")),
                request_id: None,
            })
            .await?;
        let answer = wait_answer(&client, forked.thread, sent.run).await?;
        ensure!(
            answer.contains("remember beta") && answer.contains("after fork"),
            "expected handoff context on fallback fork, got {answer:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("fallback fork test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn harness_native_subagents_persist_and_fold() -> Result<()> {
    use viz_client::protocol::{CancelWork, StopReason, SubagentState, ToolContent, WorkItem};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let thread = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("subagent-demo")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        let answer = wait_answer(&client, launched.thread, run).await?;
        ensure!(answer == "echo: subagent-demo ok", "got {answer:?}");

        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            state.subagents.len() == 2,
            "expected 2 subagents in order, got {:?}",
            state.subagents
        );
        let sub1 = &state.subagents[0];
        ensure!(sub1.session_id == "sub-1");
        ensure!(sub1.title.as_deref() == Some("Build Researcher"));
        ensure!(
            sub1.description.is_none(),
            "expected null description patch to clear description, got {:?}",
            sub1.description
        );
        ensure!(
            sub1.cwd.as_deref() == Some("/tmp/sub-work"),
            "expected omitted cwd to remain unchanged, got {:?}",
            sub1.cwd
        );
        ensure!(sub1.can_cancel);
        ensure!(
            sub1.state
                == Some(SubagentState::Idle {
                    stop_reason: Some(StopReason::EndTurn),
                })
        );
        let sub2 = &state.subagents[1];
        ensure!(sub2.session_id == "sub-2");
        ensure!(sub2.title.as_deref() == Some("Readonly Helper"));
        ensure!(!sub2.can_cancel);
        ensure!(sub2.state == Some(SubagentState::RequiresAction));

        // Verify `viz thread show` prints subagents cleanly.
        let show_text = daemon
            .cli(&["thread", "show", &launched.thread.to_string()])
            .await?;
        ensure!(
            show_text.contains("subagent: sub-1") && show_text.contains("Build Researcher"),
            "expected subagent line in `viz thread show`: {show_text}"
        );

        // Verify ToolContent::Session and folded SessionMessageRecord.
        let entries = all_entries(&client, launched.thread).await?;
        let transcript = viz_transcript::Transcript::from_entries(&entries, None);
        let has_session_tool = transcript.items.iter().any(|item| {
            matches!(
                item,
                viz_transcript::TimelineItem::Tool(tool)
                    if tool.record.content.iter().any(|block| {
                        matches!(block, ToolContent::Session { session_id } if session_id == "sub-1")
                    })
            )
        });
        ensure!(
            has_session_tool,
            "expected tool call with ToolContent::Session(sub-1)"
        );
        let session_msgs: Vec<_> = transcript
            .items
            .iter()
            .filter_map(|item| {
                if let viz_transcript::TimelineItem::SessionMessage(msg) = item {
                    Some(msg)
                } else {
                    None
                }
            })
            .collect();
        ensure!(
            session_msgs.len() == 1,
            "expected 1 folded session message, got {session_msgs:?}"
        );
        ensure!(session_msgs[0].id == "smsg-1");
        ensure!(session_msgs[0].recipient_session_id.as_deref() == Some("sub-1"));
        ensure!(session_msgs[0].text == "Check the build");

        // Unknown and non-cancellable subagents must be rejected.
        ensure!(
            client
                .request(&CancelWork {
                    thread: launched.thread,
                    item: WorkItem::Subagent {
                        session_id: "nonexistent".to_owned(),
                    },
                })
                .await
                .is_err(),
            "unknown subagent cancel should fail"
        );
        ensure!(
            client
                .request(&CancelWork {
                    thread: launched.thread,
                    item: WorkItem::Subagent {
                        session_id: "sub-2".to_owned(),
                    },
                })
                .await
                .is_err(),
            "non-cancellable subagent cancel should fail"
        );

        Ok::<_, anyhow::Error>(launched.thread)
    })
    .await
    .context("harness_native_subagents_persist_and_fold timed out")??;
    stop(&mut server).await?;

    // Restart daemon and reconnect: persisted subagents must survive restart.
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.subagents.len() == 2
                && state.subagents[0].session_id == "sub-1"
                && state.subagents[0].title.as_deref() == Some("Build Researcher")
                && state.subagents[0].description.is_none()
                && state.subagents[0].cwd.as_deref() == Some("/tmp/sub-work")
                && state.subagents[1].session_id == "sub-2",
            "persisted subagents did not survive restart: {:?}",
            state.subagents
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("subagents reconnect verification timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn cancel_subagent_reaches_active_turn_and_updates_state() -> Result<()> {
    use viz_client::protocol::{StopReason, SubagentState};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let gate = daemon.root.path().join("subagent-cancel-gate");
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("subagent-cancel {}", gate.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        wait_file(&PathBuf::from(format!("{}.started", gate.display()))).await?;

        // Wait for live SubagentUpdate to persist and appear on ThreadState
        // mid-turn.
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let state = client
                .request(&ReadThreadState {
                    thread: launched.thread,
                })
                .await?
                .state;
            if state.subagents.iter().any(|subagent| {
                subagent.session_id == "sub-live"
                    && subagent.state == Some(SubagentState::Running)
                    && subagent.can_cancel
            }) {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "timed out waiting for live subagent state, got {:?}",
                state.subagents
            );
            time::sleep(Duration::from_millis(20)).await;
        }

        // Cancel the child subagent via CLI while the parent turn is still
        // running.
        let cancel_out = daemon
            .cli(&[
                "thread",
                "cancel-subagent",
                &launched.thread.to_string(),
                "sub-live",
            ])
            .await?;
        ensure!(
            cancel_out.contains("cancelled subagent sub-live"),
            "unexpected cancel-subagent output: {cancel_out:?}"
        );

        let answer = wait_answer(&client, launched.thread, run).await?;
        ensure!(
            answer == "echo: subagent-cancelled sub-live",
            "expected harness to observe child session/cancel, got {answer:?}"
        );

        let final_state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            final_state.subagents.len() == 1
                && final_state.subagents[0].session_id == "sub-live"
                && !final_state.subagents[0].can_cancel
                && final_state.subagents[0].state
                    == Some(SubagentState::Idle {
                        stop_reason: Some(StopReason::Cancelled),
                    }),
            "unexpected final subagent state: {:?}",
            final_state.subagents
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("cancel_subagent_reaches_active_turn_and_updates_state timed out")??;
    stop(&mut server).await
}

async fn wait_file(path: &Path) -> Result<()> {
    let deadline = time::Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        ensure!(
            time::Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

async fn wait_pending_request(
    client: &TestClient,
    thread: ThreadId,
) -> Result<viz_client::protocol::RunRequest> {
    let deadline = time::Instant::now() + Duration::from_secs(10);
    loop {
        let state = client.request(&ReadThreadState { thread }).await?.state;
        if let Some(request) = state.requests.into_iter().next() {
            return Ok(request);
        }
        ensure!(
            time::Instant::now() < deadline,
            "timed out waiting for a pending request on {thread}"
        );
        time::sleep(Duration::from_millis(20)).await;
    }
}

/// The live tool call with `id`, if the current turn reported one.
fn live_tool<'a>(live: Option<&'a LiveTurn>, id: &str) -> Option<&'a ToolCall> {
    live?.entries.iter().find_map(|entry| {
        if let Body::Tool(tool) = &entry.body
            && tool.id == id
        {
            Some(tool.as_ref())
        } else {
            None
        }
    })
}

/// Every tool call in `entries` with `id`, latest first.
fn tool_calls<'a>(entries: &'a [Entry], id: &str) -> Vec<&'a ToolCall> {
    entries
        .iter()
        .filter_map(|entry| match &entry.data {
            EntryData::Transcript(transcript) => {
                if let Body::Tool(tool) = &transcript.body
                    && tool.id == id
                {
                    Some(tool.as_ref())
                } else {
                    None
                }
            }
            EntryData::ToolUpdate { .. }
            | EntryData::Prompt { .. }
            | EntryData::Run(_)
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => None,
        })
        .collect()
}

/// Polls `thread`'s state until `ready` holds.
async fn wait_state(
    client: &TestClient,
    thread: ThreadId,
    what: &str,
    ready: impl Fn(&ThreadState) -> bool,
) -> Result<ThreadState> {
    let deadline = time::Instant::now() + Duration::from_secs(10);
    loop {
        let state = client.request(&ReadThreadState { thread }).await?.state;
        if ready(&state) {
            return Ok(state);
        }
        ensure!(
            time::Instant::now() < deadline,
            "timed out waiting for {what}: {state:?}"
        );
        time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_v2_turn_settles_once_from_its_idle_state() -> Result<()> {
    use viz_client::protocol::{FileChange, ToolContent};

    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;

        let answer = complete(&client, thread, "hello").await?;
        ensure!(answer == "echo: hello", "unexpected v2 answer: {answer:?}");
        complete(&client, thread, "tool-stream").await?;
        complete(&client, thread, "diff").await?;

        let failed = send(&client, thread, "error").await?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(failed),
                timeout_ms: Some(10_000),
            })
            .await?;
        let state = outcome.run.context("no failed run")?.state;
        ensure!(
            matches!(&state, RunState::Failed { error: Some(error) } if error.contains("model overloaded")),
            "an error stop after acceptance did not fail the run: {state:?}"
        );

        let entries = all_entries(&client, thread).await?;
        let ends = entries
            .iter()
            .filter(|entry| matches!(entry.data, EntryData::Run(_)))
            .count();
        ensure!(ends == 4, "four v2 turns settled {ends} times");

        let stream = tool_calls(&entries, "stream-tool");
        let streamed: String = stream
            .first()
            .context("the streamed tool is missing")?
            .content
            .iter()
            .filter_map(|content| match content {
                ToolContent::Block(block) => block.payload.get("text")?.as_str(),
                ToolContent::Diff(_) | ToolContent::Terminal(_) | ToolContent::Session { .. } => {
                    None
                }
            })
            .collect();
        ensure!(
            streamed == "compiling\ntesting\n",
            "streamed tool output was not appended in order: {streamed:?}"
        );

        let diff = tool_calls(&entries, "diff-tool");
        let diffs: Vec<_> = diff
            .first()
            .context("the diff tool is missing")?
            .diffs()
            .map(|diff| (diff.path.rsplit('/').next().unwrap_or_default(), &diff.change, diff.old_text.as_deref(), diff.new_text.as_str()))
            .collect();
        let cwd = client.request(&ReadThreadState { thread }).await?.state.cwd;
        ensure!(
            diffs
                == [
                    (
                        "renamed.txt",
                        &FileChange::Move {
                            from: format!("{cwd}/old.txt")
                        },
                        Some("keep\nbefore\n"),
                        "keep\nafter\n"
                    ),
                    ("added.txt", &FileChange::Add, None, "fresh\n"),
                ],
            "the structured diff did not fold into per-file hunks: {diffs:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("a_v2_turn_settles_once_from_its_idle_state timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn cancelling_one_v2_terminal_or_tool_leaves_the_turn_running() -> Result<()> {
    use viz_client::protocol::{CancelWork, ToolCallStatus, WorkItem};

    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let prompt = format!("cancellable {}", release.display());
        let run = send(&client, thread, &prompt).await?;
        wait_file(&release.with_extension("started")).await?;
        let terminal = WorkItem::Terminal {
            id: "long-terminal".to_owned(),
        };
        let search = WorkItem::ToolCall {
            id: "long-search".to_owned(),
        };
        wait_state(&client, thread, "cancellable work", |state| {
            state.cancellable.contains(&terminal) && state.cancellable.contains(&search)
        })
        .await?;

        let refused = client
            .request(&CancelWork {
                thread,
                item: WorkItem::Terminal {
                    id: "unknown".to_owned(),
                },
            })
            .await;
        ensure!(
            refused.is_err(),
            "work the harness never offered was cancelled"
        );

        let cancelled = daemon
            .cli(&[
                "thread",
                "cancel-terminal",
                &thread.to_string(),
                "long-terminal",
            ])
            .await?;
        ensure!(
            cancelled.contains("cancelled terminal long-terminal"),
            "unexpected cancel-terminal output: {cancelled:?}"
        );
        client
            .request(&CancelWork {
                thread,
                item: search.clone(),
            })
            .await?;
        wait_state(&client, thread, "the cancelled work to clear", |state| {
            state.cancellable.is_empty()
        })
        .await?;

        let running = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(200),
            })
            .await?;
        ensure!(
            running.end == WaitEnd::TimedOut
                && running.run.as_ref().map(|run| &run.state) == Some(&RunState::Running),
            "cancelling one terminal and one tool ended the turn: {running:?}"
        );

        fs::write(&release, "")?;
        let answer = wait_answer(&client, thread, run).await?;
        ensure!(
            answer == format!("echo: {prompt}"),
            "unexpected answer: {answer:?}"
        );
        let entries = all_entries(&client, thread).await?;
        for id in ["long-command", "long-search"] {
            let status = tool_calls(&entries, id).first().map(|tool| tool.status);
            ensure!(
                status == Some(ToolCallStatus::Failed),
                "the cancelled {id} ended {status:?}"
            );
        }
        let command = tool_calls(&entries, "long-command");
        let output = command
            .first()
            .and_then(|tool| tool.terminals.first())
            .map(|terminal| (terminal.output.as_str(), terminal.exit.is_some()));
        ensure!(
            output == Some(("started\ncancelled\n", true)),
            "the agent terminal's output and exit were not shown: {output:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("cancelling_one_v2_terminal_or_tool_leaves_the_turn_running timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn v2_background_work_outlives_its_turn_until_cancelled() -> Result<()> {
    use viz_client::protocol::{CancelWork, WorkItem};

    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        complete(&client, thread, "background").await?;
        let work = WorkItem::Terminal {
            id: "background-terminal".to_owned(),
        };
        wait_state(&client, thread, "background work", |state| {
            state.background == [work.clone()] && state.cancellable == [work.clone()]
        })
        .await?;

        client
            .request(&CancelWork {
                thread,
                item: work.clone(),
            })
            .await?;
        wait_state(&client, thread, "the background work to end", |state| {
            state.background.is_empty() && state.cancellable.is_empty()
        })
        .await?;
        anyhow::Ok(())
    })
    .await
    .context("v2_background_work_outlives_its_turn_until_cancelled timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn a_crashed_v2_prompt_is_retried_under_its_key_without_running_twice() -> Result<()> {
    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let release = daemon.root.path().join("release");
    // The harness inserts the prompt but never confirms it, so viz cannot
    // know it arrived.
    let prompt = format!("hold-unanswered {}", release.display());
    let thread = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        // The first prompt makes the session one the harness has saved.
        complete(&client, thread, "hello").await?;
        send(&client, thread, &prompt).await?;
        wait_file(&release.with_extension("started")).await?;
        anyhow::Ok(thread)
    })
    .await
    .context("starting the held v2 prompt timed out")??;

    // Crash mid-turn. The orphaned harness exits on its closed pipe once
    // released, without recording an answer.
    server.kill().await?;
    server.wait().await?;
    fs::write(&release, "")?;

    let mut restarted = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut restarted, &endpoint).await?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        let state = outcome.run.context("the restart queued no run")?.state;
        ensure!(
            state
                == RunState::Completed {
                    answer: Some("echo: Continue from where you left off.".to_owned())
                },
            "the retried prompt did not continue: {state:?}"
        );
        let cwd = client.request(&ReadThreadState { thread }).await?.state.cwd;
        let executed = Daemon::v2_prompts(Path::new(&cwd), "executed")?;
        let deduplicated = Daemon::v2_prompts(Path::new(&cwd), "deduplicated")?;
        ensure!(
            deduplicated == [prompt.clone()],
            "the interrupted prompt was not resent under its key: {deduplicated:?}"
        );
        ensure!(
            executed
                == [
                    "hello".to_owned(),
                    prompt.clone(),
                    "Continue from where you left off.".to_owned()
                ],
            "the harness ran the interrupted prompt again: {executed:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("a_crashed_v2_prompt_is_retried_under_its_key_without_running_twice timed out")??;
    stop(&mut restarted).await
}

/// A pseudo-terminal for driving the TUI as a person would.
#[cfg(feature = "tui")]
struct Pty {
    master: fs::File,
    slave: PathBuf,
}

#[cfg(feature = "tui")]
impl Pty {
    fn open(columns: u16, rows: u16) -> Result<Self> {
        use std::os::unix::ffi::OsStringExt as _;

        use rustix::{pty, termios};

        let master = pty::openpt(pty::OpenptFlags::RDWR | pty::OpenptFlags::NOCTTY)?;
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
        pty::grantpt(&master)?;
        pty::unlockpt(&master)?;
        let slave = PathBuf::from(std::ffi::OsString::from_vec(
            pty::ptsname(&master, Vec::new())?.into_bytes(),
        ));
        termios::tcsetwinsize(
            &master,
            termios::Winsize {
                ws_row: rows,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )?;
        Ok(Self {
            master: fs::File::from(master),
            slave,
        })
    }

    fn terminal(&self) -> Result<Stdio> {
        Ok(fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.slave)?
            .into())
    }

    /// Everything the program writes, read on a thread until it closes the
    /// terminal.
    fn screen(&self) -> Result<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>> {
        use std::io::Read as _;

        let mut master = self.master.try_clone()?;
        let (send, screen) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(read @ 1..) = master.read(&mut buf) {
                if send.send(buf[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(screen)
    }

    fn type_keys(&self, keys: &[u8]) -> Result<()> {
        use std::io::Write as _;

        (&self.master).write_all(keys)?;
        Ok(())
    }
}

/// Reads `screen` into `seen` until it shows `wanted`.
#[cfg(feature = "tui")]
async fn until_shown(
    screen: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    seen: &mut Vec<u8>,
    wanted: &str,
) -> Result<()> {
    time::timeout(Duration::from_secs(15), async {
        while !String::from_utf8_lossy(seen).contains(wanted) {
            let chunk = screen.recv().await.context("the terminal closed")?;
            seen.extend(chunk);
        }
        Ok(())
    })
    .await
    .with_context(|| format!("the TUI never showed {wanted:?}"))?
}

/// While the TUI owns the terminal, its diagnostics go to a log file: the
/// screen shows only the TUI, and the log holds what it reported.
#[cfg(feature = "tui")]
#[tokio::test]
async fn tui_diagnostics_go_to_a_log_while_it_owns_the_terminal() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    connect(&mut server, &daemon.endpoint()).await?;
    let state = daemon.root.path().join("tui-state");
    let pty = Pty::open(100, 30)?;
    let mut screen = pty.screen()?;
    let mut tui = viz_command()
        .current_dir(daemon.root.path())
        .env("VIZ_SOCKET", daemon.socket.as_path())
        .env("HOME", daemon.root.path())
        .env("XDG_CONFIG_HOME", daemon.root.path())
        .env("XDG_STATE_HOME", &state)
        .env("TERM", "xterm-256color")
        .env("RUST_LOG", "viz_rpc=debug")
        .stdin(pty.terminal()?)
        .stdout(pty.terminal()?)
        .stderr(pty.terminal()?)
        .kill_on_drop(true)
        .spawn()
        .context("starting the TUI")?;
    let mut seen = Vec::new();
    until_shown(&mut screen, &mut seen, "Ask anything").await?;
    pty.type_keys(b"\x04")?;
    let status = time::timeout(Duration::from_secs(10), tui.wait()).await??;
    ensure!(status.success(), "the TUI exited with {status}");
    let shown = String::from_utf8_lossy(&seen);
    ensure!(
        !shown.contains("connected to viz server"),
        "a diagnostic reached the screen: {shown}"
    );
    let log = fs::read_to_string(state.join("viz/logs/tui.log"))?;
    ensure!(
        log.contains("connected to viz server"),
        "the log lacks the connection diagnostic: {log}"
    );
    stop(&mut server).await
}

/// Hang up only the display after a frame. The input terminal stays open
/// so we can inspect its line discipline after the failed redraw.
#[cfg(feature = "tui")]
#[tokio::test]
async fn tui_restores_input_after_display_write_failure() -> Result<()> {
    use std::io::Read as _;

    use rustix::termios::tcgetattr;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    connect(&mut server, &daemon.endpoint()).await?;
    let input = Pty::open(100, 30)?;
    let display = Pty::open(100, 30)?;
    let original = tcgetattr(&input.master)?;
    let mut tui = viz_command()
        .current_dir(daemon.root.path())
        .env("VIZ_SOCKET", daemon.socket.as_path())
        .env("HOME", daemon.root.path())
        .env("TERM", "xterm-256color")
        .stdin(input.terminal()?)
        .stdout(display.terminal()?)
        .stderr(input.terminal()?)
        .kill_on_drop(true)
        .spawn()?;
    let mut screen = input.screen()?;
    let frame = tokio::task::spawn_blocking(move || -> Result<fs::File> {
        let mut master = display.master;
        let mut seen = Vec::new();
        let mut buf = [0; 4096];
        while !String::from_utf8_lossy(&seen).contains("Ask anything") {
            let n = master.read(&mut buf)?;
            ensure!(n > 0);
            seen.extend_from_slice(&buf[..n]);
        }
        Ok(master)
    });
    let master = time::timeout(Duration::from_secs(15), frame).await???;
    ensure!(tcgetattr(&input.master)?.local_modes != original.local_modes);
    drop(master);
    input.type_keys(b"x")?;
    let status = time::timeout(Duration::from_secs(10), tui.wait()).await??;
    ensure!(!status.success());
    ensure!(
        tcgetattr(&input.master)?.local_modes == original.local_modes,
        "raw mode leaked"
    );
    until_shown(&mut screen, &mut Vec::new(), "\x1b[?25h").await?;
    stop(&mut server).await
}
