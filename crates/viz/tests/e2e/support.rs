//! Shared black-box E2E harness: isolated daemons, test clients, raw framing,
//! draft editors, fake tailnet `LocalAPI`, and workflow helpers.

#![expect(
    clippy::too_many_lines,
    reason = "end-to-end workflows and their harness helpers read in sequence; \
              splitting them across helpers would hide the order they prove"
)]

use std::fmt::Write as _;
pub use std::{
    collections::BTreeMap,
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub use anyhow::{Context, Result, bail, ensure};
pub use serde_json::json;
pub use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time,
};
pub use viz_client::{
    Change, Client, Endpoint, Error, HydrateThreadState, PeerIdentity, SessionEvent, SessionHandle,
    core::{Core, Effect, Msg},
    draft::{DraftData, DraftEffect, DraftMsg, Edit, Store, SubmissionEffect, SubmissionMsg},
    protocol::{
        AnswerRequest, Body, Caller, ConfigOption, ConfigureThread, CreateProject, DeleteThread,
        Entry, EntryAnchor, EntryData, EntryId, EnvironmentId, EnvironmentList, FormValue, HELLO,
        Harness, HarnessOptions, HarnessRequestId, Hello, HelloError, HelloRequest, HostId,
        IdempotencyKey, LaunchIdentity, LaunchThread, Launched, ListEntries, ListEnvironments,
        ListProjects, ListRequests, ListThreads, LiveTurn, Method, OptionChange, OptionRole,
        OptionValue, PROTOCOL_VERSION, Patch, Placement, Prompt, PromptCause, PromptRef,
        ReadThreadState, RenameProject, RequestAnswer, RequestBody, RequestBodyView, RetrySetup,
        RunCheckpoint, RunEnd, RunFailureCertainty, RunFailureReason, RunId, RunState, RunStatus,
        SendInput, SetupFailureReason, StopReason, StopScope, StopThread, ThreadChange, ThreadId,
        ThreadList, ThreadState, ThreadStatus, ThreadSummary, ToolCall, TranscriptEntry,
        UpdateThread, WaitEnd, WaitThread, WaitUntil, WatchGeneration, WatchWorkspace, WireBytes,
        WorktreeTarget, decode, encode, limits,
        rpc::{ErrorCode, RequestFrame, ResponseFrame, RpcErrorData, ServerFrame},
    },
};

pub fn pack_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(
        &u32::try_from(payload.len())
            .expect("frame fits u32")
            .to_be_bytes(),
    );
    out.extend_from_slice(payload);
    out
}

pub async fn write_raw_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    writer.write_all(&pack_frame(payload)).await?;
    Ok(())
}

pub async fn read_raw_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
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
pub const EXIT_QUESTION: i32 = 6;

pub const EXIT_TIMED_OUT: i32 = 7;

pub const EXIT_NOT_FOUND: i32 = 8;

pub const EXIT_CONFLICT: i32 = 10;

pub const EXIT_PARTIAL: i32 = 11;

/// A long-lived `viz mcp` relay connected to one daemon.
pub struct McpRelay {
    child: Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: BufReader<tokio::process::ChildStdout>,
    next: u64,
}

impl McpRelay {
    /// Sends one JSON-RPC request and reads its matching reply.
    pub async fn request(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.next += 1;
        let id = self.next;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let stdin = self.stdin.as_mut().context("viz mcp input is closed")?;
        stdin.write_all(format!("{request}\n").as_bytes()).await?;
        stdin.flush().await?;
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).await?;
            ensure!(read > 0, "viz mcp closed before answering {method}");
            let reply: serde_json::Value = serde_json::from_str(&line)?;
            if reply.get("id").and_then(serde_json::Value::as_u64) == Some(id) {
                return Ok(reply);
            }
        }
    }

    /// Calls MCP tool `name` with `arguments`.
    pub async fn tool(
        &mut self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Closes the relay's input and waits for it to exit.
    pub async fn finish(mut self) -> Result<std::process::ExitStatus> {
        drop(self.stdin.take());
        Ok(self.child.wait().await?)
    }
}

/// An isolated viz daemon whose state survives restarts within one test.
pub struct Daemon {
    pub root: tempfile::TempDir,
    pub config: PathBuf,
    pub socket: viz_config::SocketPath,
    pub database: PathBuf,
}

/// Creates an isolated `viz` subprocess command while forwarding LLVM coverage
/// profile output when running under `cargo llvm-cov`.
pub fn viz_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_viz"));
    command.env_clear();
    if let Some(profile) = env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

impl Daemon {
    pub fn new() -> Result<Self> {
        Self::named("smoke")
    }

    pub fn named(environment: &str) -> Result<Self> {
        Self::setup(environment, "", "", false)
    }

    pub fn with_other_harness() -> Result<Self> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
        let other = format!(
            "[server.harnesses.other]\ncommand = \"python3\"\nargs = [ {} ]\n",
            toml_string(&fixture)?
        );
        Self::configured("continued", "default_harness = \"echo\"\n", &other)
    }

    /// A daemon whose echo harness speaks ACP v2.
    pub fn v2() -> Result<Self> {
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
    pub fn gated() -> Result<(Self, PathBuf)> {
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
    pub fn v2_prompts(cwd: &Path, log: &str) -> Result<Vec<String>> {
        match fs::read_to_string(cwd.join(format!(".echo-acp-v2-{log}"))) {
            Ok(log) => log
                .lines()
                .map(|line| Ok(serde_json::from_str(line)?))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    /// Every prompt the v2 echo harness in `cwd` recorded with its exact
    /// content blocks, executed or deduplicated, in order.
    pub fn v2_blocks(cwd: &Path) -> Result<Vec<serde_json::Value>> {
        match fs::read_to_string(cwd.join(".echo-acp-v2-blocks")) {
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
    pub fn broken() -> Result<Self> {
        Self::setup("broken", "", "", true)
    }

    /// A daemon with extra server and harness configuration.
    pub fn configured(environment: &str, server_extra: &str, harness_extra: &str) -> Result<Self> {
        Self::setup(environment, server_extra, harness_extra, false)
    }

    pub fn setup(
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

    pub fn declare(&self, declarations: &str) -> Result<()> {
        let config = fs::read_to_string(&self.config)?;
        fs::write(&self.config, format!("{config}\n{declarations}\n"))?;
        Ok(())
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::Unix(self.socket.clone())
    }

    /// Runs the `viz` CLI against this daemon, as an agent's shell would,
    /// and returns its standard output.
    pub async fn cli(&self, args: &[&str]) -> Result<String> {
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
    pub async fn cli_json(&self, args: &[&str]) -> Result<(Option<i32>, serde_json::Value)> {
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
    pub async fn cli_status(&self, args: &[&str]) -> Result<std::process::Output> {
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
    pub async fn mcp(&self, binding: &str) -> Result<(std::process::ExitStatus, String, String)> {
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

    /// Starts an already-connected `viz mcp` relay with `binding`, for
    /// several calls on one connection.
    pub fn mcp_relay(&self, binding: &str) -> Result<McpRelay> {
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
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("running viz mcp")?;
        let stdin = relay.stdin.take().context("viz mcp has no stdin")?;
        let stdout = relay.stdout.take().context("viz mcp has no stdout")?;
        Ok(McpRelay {
            child: relay,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            next: 0,
        })
    }

    pub fn command(&self) -> Result<Command> {
        self.command_with_config(&self.config)
    }

    /// The server command pointed at `config` instead of this daemon's own
    /// configuration file.
    pub fn command_with_config(&self, config: &Path) -> Result<Command> {
        let mut command = viz_command();
        command
            .arg("server")
            .arg("--config")
            .arg(config)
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

    pub fn spawn(&self) -> Result<Child> {
        self.command()?
            .spawn()
            .context("starting isolated viz server")
    }

    pub fn link_peer(&self, name: &str, socket: &Path) -> Result<()> {
        self.append(&format!(
            "\n[environments.{name}]\nendpoint = \"unix:{}\"\n",
            socket.display()
        ))
    }

    pub fn append(&self, settings: &str) -> Result<()> {
        let mut config = fs::read_to_string(&self.config)?;
        config.push_str(settings);
        fs::write(&self.config, config)?;
        Ok(())
    }
}

/// A test client: one direct RPC connection for commands, plus an optional
/// owning connection task when a test needs sequenced watches.
pub struct TestClient {
    pub connection: viz_client::Connection,
    pub endpoint: Endpoint,
    pub session: Option<TestSession>,
}

pub struct TestSession {
    pub handle: SessionHandle,
    pub events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    pub workspace: Option<viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>>,
    pub thread: Option<viz_client::ConnectedThread>,
    pub connected: bool,
}

impl TestClient {
    /// Reads `thread`'s summary and detailed state and checks that they agree
    /// on its status and its model and thinking labels, as every client shows
    /// them.
    pub async fn agreeing_projections(
        &self,
        thread: ThreadId,
    ) -> Result<(ThreadSummary, ThreadState)> {
        let summary = self
            .request(&ListThreads::default())
            .await?
            .threads
            .into_iter()
            .find(|summary| summary.id == thread)
            .context("the thread is missing from the list")?;
        let state = self.request(&ReadThreadState { thread }).await?.state;
        let label = |role| {
            state
                .options
                .iter()
                .find(|option| option.role() == role)
                .and_then(ConfigOption::selected_label)
                .map(str::to_owned)
        };
        ensure!(
            summary.status == state.status,
            "the summary says {:?} while the state says {:?}",
            summary.status,
            state.status
        );
        ensure!(
            summary.model == label(OptionRole::Model)
                && summary.thinking == label(OptionRole::Thinking),
            "the summary labels {:?}/{:?} differ from the state's options {:?}",
            summary.model,
            summary.thinking,
            state.options
        );
        Ok((summary, state))
    }

    pub async fn connect(endpoint: &Endpoint, environment: Option<&str>) -> Result<Self> {
        let connection = Client::connect(endpoint, environment).await?;
        Ok(Self {
            connection,
            endpoint: endpoint.clone(),
            session: None,
        })
    }

    pub const fn hello(&self) -> &Hello {
        &self.connection.hello
    }

    pub fn requests(&self) -> Client {
        self.connection.client.clone()
    }

    pub fn live_client(&self) -> Result<Client> {
        self.session
            .as_ref()
            .and_then(|session| session.handle.live())
            .map(|live| live.client)
            .context("the test session is not live")
    }

    pub async fn request<M: Method>(&self, params: &M) -> viz_client::Result<M::Response> {
        self.connection.client.request(params).await
    }

    pub async fn hydrate_thread_state(
        &self,
        thread: ThreadId,
        state: &mut ThreadState,
    ) -> viz_client::Result<()> {
        state
            .hydrate_thread_state(&self.connection.client, thread)
            .await
    }

    pub async fn start_session(&mut self, selected: Option<ThreadId>) -> Result<()> {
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

    pub async fn ensure_session(&mut self) -> Result<()> {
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

    pub async fn wait_connected(&mut self) -> Result<()> {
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

    pub async fn wait_for_tool(&mut self, thread: ThreadId, title: &str) -> Result<()> {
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

    pub async fn wait_disconnected(&mut self) -> Result<()> {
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

    pub async fn watch_workspace(
        &mut self,
    ) -> Result<viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>> {
        self.ensure_session().await?;
        self.session
            .as_ref()
            .and_then(|session| session.workspace.clone())
            .context("the session has no workspace baseline")
    }

    pub async fn watch_thread(&mut self, thread: ThreadId) -> Result<Option<Change>> {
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

    pub async fn recv(&mut self) -> Option<Change> {
        self.session.as_mut()?.recv_change().await
    }

    pub async fn next_head(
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

    pub async fn restore_watches(&mut self, selected: Option<ThreadId>) -> Result<RestoredWatches> {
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
    pub async fn next_event(&mut self) -> Option<SessionEvent> {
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

    pub async fn recv_change(&mut self) -> Option<Change> {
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
pub struct RestoredWatches {
    pub workspace: viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>,
    pub thread: Option<viz_client::ConnectedThread>,
}

/// A session whose first `Connected` callback stalls. Holding the connection
/// task still while another connection commits enough changes overflows the
/// real notification inbox and exercises the session's own reconnect path.
pub struct SlowSession {
    pub handle: SessionHandle,
    pub events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
}

impl SlowSession {
    pub fn start(endpoint: &Endpoint, selected: Option<ThreadId>) -> (Self, Arc<AtomicBool>) {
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

    pub async fn wait_connected(&mut self) -> Result<SessionEvent> {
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
pub struct PageHold {
    pub endpoint: Endpoint,
    pub held: tokio::sync::oneshot::Receiver<()>,
    pub release: tokio::sync::oneshot::Sender<()>,
}

pub type Hold = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

impl PageHold {
    pub fn start(listen: PathBuf, upstream: PathBuf) -> Result<Self> {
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
    pub async fn forward(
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

    pub fn requests_next_page(frame: &[u8]) -> bool {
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
pub struct WatchHold {
    pub endpoint: Endpoint,
    pub held: tokio::sync::oneshot::Receiver<()>,
    pub release: tokio::sync::oneshot::Sender<()>,
}

impl WatchHold {
    pub fn start(listen: PathBuf, upstream: PathBuf) -> Result<Self> {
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

    pub async fn forward(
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

    pub fn watches_workspace(frame: &[u8]) -> bool {
        decode::<RequestFrame>(frame).is_ok_and(|request| request.method == WatchWorkspace::NAME)
    }
}

/// Retries until the daemon accepts connections, failing if it exits first.
pub async fn connect(server: &mut Child, endpoint: &Endpoint) -> Result<TestClient> {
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

pub async fn stop(server: &mut Child) -> Result<()> {
    if server.try_wait()?.is_none() {
        #[cfg(unix)]
        if let Some(pid) = server.id().and_then(|id| {
            i32::try_from(id)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        }) && rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok()
            && time::timeout(Duration::from_secs(5), server.wait())
                .await
                .is_ok()
        {
            return Ok(());
        }
        server
            .kill()
            .await
            .context("stopping isolated viz server")?;
    }
    Ok(())
}

pub async fn check_request_namespaces(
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

pub fn unix_ms() -> i64 {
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
pub fn attempt_count(daemon: &Daemon, prompt: &str) -> Result<u64> {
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

pub async fn wait_failed(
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

pub async fn latest_run_end(client: &TestClient, thread: ThreadId) -> Result<RunEnd> {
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
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => None,
        })
        .next_back()
        .context("the thread has no run end entry")
}

/// A whole blob upload and a download can overlap ordinary RPCs.
pub async fn transfer_attachment(driver: &TestClient, thread: ThreadId) -> Result<()> {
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

/// Editors show a pill's sigil; the wire and the harness see only its name.
/// A file arrives as a link labeled by its name and a model as a `viz://model`
/// URI.
pub async fn pills_reach_the_harness_by_name(client: &TestClient, thread: ThreadId) -> Result<()> {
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

pub async fn authentication_failure_is_recorded(
    client: &TestClient,
    thread: ThreadId,
) -> Result<()> {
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

pub async fn delegate_through_the_tools(daemon: &Daemon) -> Result<()> {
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

pub async fn cancel_a_wait(daemon: &Daemon, wait: &str) -> Result<()> {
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

/// The occurrences of schedule `tick` whose prompts started in `home`, in
/// order.
pub async fn occurrences(client: &TestClient, home: ThreadId) -> Result<Vec<jiff::Timestamp>> {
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
            | EntryData::Run(_)
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => None,
        })
        .collect())
}

/// The states of `bot`'s dreams once at least `count` have settled, oldest
/// first.
pub async fn settled_dreams(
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
pub async fn dream(daemon: &Daemon) -> Result<String> {
    let (_, started) = daemon
        .cli_json(&["bot", "dream", "--json", "keeper"])
        .await?;
    Ok(started["id"].as_str().context("no dream id")?.to_owned())
}

/// The state `keeper`'s dream `id` settles in.
pub async fn settled_dream(daemon: &Daemon, id: &str) -> Result<serde_json::Value> {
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

pub async fn fired(daemon: &Daemon, reminder: &str) -> Result<String> {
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
pub async fn local_api(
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

pub async fn exercise_tailnet(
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

/// A remote child whose first delegated run completed.
pub struct DeliveredChild {
    pub parent: ThreadId,
    pub id: ThreadId,
    pub first_run: RunId,
}

pub async fn verify_remote_follow_ups(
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

pub async fn manage_a_thread_through_the_cli(daemon: &Daemon, thread: &str) -> Result<()> {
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

pub async fn wait_pending_state(client: &mut TestClient, thread: ThreadId) -> Result<ThreadState> {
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

pub fn has_probed_echo<'a>(harnesses: impl IntoIterator<Item = &'a Harness>) -> bool {
    harnesses
        .into_iter()
        .any(|harness| harness.id == "echo" && !harness.options.is_empty())
}

pub async fn wait_for_probed_echo(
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

pub async fn check_model_configuration(client: &TestClient, root: &Path) -> Result<()> {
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

pub fn git(repo: &Path, args: &[&str]) -> Result<()> {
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

/// Commits `paths` in `repo` as a test edit, so a later bot read observes it.
pub fn commit_files(repo: &Path, message: &str, paths: &[&str]) -> Result<()> {
    let mut add = vec!["add"];
    add.extend_from_slice(paths);
    git(repo, &add)?;
    git(
        repo,
        &[
            "-c",
            "user.name=viz",
            "-c",
            "user.email=viz@example.invalid",
            "commit",
            "-q",
            "-m",
            message,
        ],
    )
}

pub fn init_repo(repo: &Path) -> Result<()> {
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

pub async fn stop_pending_input_into_draft(existing: Option<&str>, expected: &str) -> Result<()> {
    use viz_client::protocol::{DeleteDraft, Draft, DraftId, DraftWritten, ReadDraft, SaveDraft};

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
        let before_stop = match (
            client.request(&ReadDraft { draft: draft_id }).await?,
            existing,
        ) {
            (Some(draft), Some(existing)) => {
                ensure!(
                    draft.prompt.text == existing,
                    "the draft before stop was not the saved text"
                );
                Some(draft.revision)
            }
            (None, None) => None,
            (draft, existing) => {
                bail!("unexpected draft before stop: {draft:?} (existing {existing:?})");
            }
        };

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
        if let Some(previous) = before_stop {
            ensure!(
                draft.revision > previous,
                "stop did not advance the draft revision: {previous} -> {}",
                draft.revision
            );
        } else {
            ensure!(
                draft.revision > 0,
                "a new draft has no positive revision: {}",
                draft.revision
            );
        }

        let stale_save = client
            .request(&SaveDraft {
                draft: Draft {
                    id: draft_id,
                    prompt: Prompt::new("stale autosave"),
                    updated_at: 999,
                },
                expected_revision: before_stop,
            })
            .await?;
        ensure!(
            stale_save
                == DraftWritten::Conflict {
                    revision: Some(draft.revision)
                },
            "a stale autosave did not conflict: {stale_save:?}"
        );
        let after_save = client
            .request(&ReadDraft { draft: draft_id })
            .await?
            .context("thread draft disappeared after a stale autosave")?;
        ensure!(
            after_save == draft,
            "a stale autosave changed the recovered draft: {after_save:?}"
        );

        let stale_delete = client
            .request(&DeleteDraft {
                draft: draft_id,
                expected_revision: before_stop.unwrap_or(0),
            })
            .await?;
        ensure!(
            stale_delete
                == DraftWritten::Conflict {
                    revision: Some(draft.revision)
                },
            "a stale delete did not conflict: {stale_delete:?}"
        );
        let after_delete = client
            .request(&ReadDraft { draft: draft_id })
            .await?
            .context("thread draft disappeared after a stale delete")?;
        ensure!(
            after_delete == draft && after_delete.prompt.text == expected,
            "a stale delete changed the recovered draft: {after_delete:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("stop-to-draft test timed out")?
}

/// Calls viz tool `name` as `thread`'s agent does, through its harness's
/// MCP server, and returns the tool's JSON result.
pub async fn tool(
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
pub async fn spawn_task(client: &TestClient, parent: ThreadId, text: &str) -> Result<ThreadId> {
    let task = tool(client, parent, "agent_spawn", json!({ "text": text })).await?;
    Ok(task["id"].as_str().context("no child id")?.parse()?)
}

/// Waits through `parent`'s tools until its subagent `task` finishes or asks,
/// and returns how the wait ended.
pub async fn wait_end(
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
pub async fn wait_task(
    client: &TestClient,
    parent: ThreadId,
    task: ThreadId,
) -> Result<serde_json::Value> {
    let waited = wait_end(client, parent, task).await?;
    ensure!(waited["end"] == "done", "the task asked instead: {waited}");
    Ok(waited["task"].clone())
}

pub async fn send(client: &TestClient, thread: ThreadId, prompt: &str) -> Result<RunId> {
    Ok(client
        .request(&SendInput {
            thread,
            prompt: Some(Prompt::new(prompt)),
            request_id: None,
        })
        .await?
        .run)
}

pub async fn wait_answer(client: &TestClient, thread: ThreadId, run: RunId) -> Result<String> {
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

pub fn attempts(path: &Path) -> Result<usize> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(contents.lines().count()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

pub async fn wait_for_attempts(path: &Path, expected: usize) -> Result<()> {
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
pub async fn wait_for_state(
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

pub fn hold_releases(root: &Path, prefix: &str, count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|index| root.join(format!("{prefix}-{index}")))
        .collect()
}

/// Waits until every held run in `releases` has started. The fixture leaves
/// `.started` files behind, so a finished run still counts.
pub async fn wait_started(releases: &[PathBuf]) -> Result<()> {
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

pub async fn interrupted(client: &TestClient, thread: ThreadId, run: RunId) -> Result<bool> {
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

pub fn prose_segments(entries: &[Entry]) -> Vec<(EntryId, &str)> {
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

/// Sends SIGTERM and waits for the connection to close.
pub async fn terminate(server: &mut Child, client: &mut TestClient) -> Result<()> {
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

pub async fn restore_after_restart(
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
pub async fn complete(client: &TestClient, thread: ThreadId, prompt: &str) -> Result<String> {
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

pub async fn restore_prompt(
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

pub async fn permissions_auto_approve(client: &TestClient, thread: ThreadId) -> Result<()> {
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

pub fn toml_string(path: &Path) -> Result<String> {
    serde_json::to_string(path.to_str().context("fixture path must be UTF-8")?).map_err(Into::into)
}

/// A harness config line setting environment variable `name` to a new secret
/// file under `dir` holding `value`.
pub fn env_secret_file(dir: &Path, name: &str, value: &str) -> Result<String> {
    let path = dir.join(name);
    fs::write(&path, value)?;
    Ok(format!(
        "env.{name} = {{ file = {} }}\n",
        toml_string(&path)?
    ))
}

pub fn has_tool_title(entries: &[Entry], title: &str) -> bool {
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
pub async fn deletion_reset(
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

/// A real editor that advances debounce timers explicitly.
pub struct Editor {
    pub store: Store,
    pub core: Core,
    pub handle: SessionHandle,
    pub events: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    pub data: DraftData,
    pub due: Option<DraftMsg>,
}

impl Editor {
    pub async fn open(daemon: &Daemon, target: Msg) -> Result<Self> {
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

    pub async fn act(&mut self, msg: Msg) -> Result<()> {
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

    pub async fn submit(&mut self, client: &Client) -> Result<()> {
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

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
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

    pub async fn type_and_save(&mut self, text: &str) -> Result<()> {
        self.type_text(text).await?;
        let due = self.due.take().context("missing debounce")?;
        self.act(Msg::Draft(Box::new(due))).await
    }

    pub async fn follow(&mut self) -> Result<()> {
        let event = self.events.recv().await.context("editor disconnected")?;
        self.act(Msg::Session(Box::new(event))).await
    }

    pub async fn shows(&mut self, text: &str) -> Result<()> {
        while self.data.text != text {
            self.follow().await?;
        }
        Ok(())
    }
}

pub async fn drop_launch_reply(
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

pub fn big_tool(entry: &TranscriptEntry) -> Option<&ToolCall> {
    let Body::Tool(tool) = &entry.body else {
        return None;
    };
    (tool.id == "big-tool").then_some(tool)
}

pub fn big_tool_entry(entries: &[Entry]) -> Option<&Entry> {
    entries.iter().find(|entry| {
        let EntryData::Transcript(transcript) = &entry.data else {
            return false;
        };
        big_tool(transcript).is_some()
    })
}

pub fn live_big_tool(live: Option<&LiveTurn>) -> Option<ToolCall> {
    live?.entries.iter().find_map(big_tool).cloned()
}

pub async fn committed_big_tool(viewer: &mut TestClient) -> Result<Entry> {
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

pub fn assert_bounded_big_tool(entry: &Entry) -> Result<()> {
    ensure!(
        entry.full.is_some(),
        "big tool lost its full-payload marker"
    );
    ensure!(
        encode(entry)?.len() <= limits::ENTRY_WIRE_BUDGET,
        "big tool exceeded the whole-entry wire budget"
    );
    Ok(())
}

pub async fn all_entries(writer: &TestClient, thread: ThreadId) -> Result<Vec<Entry>> {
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

pub async fn paginated_entries(
    client: &TestClient,
    thread: ThreadId,
    limit: u16,
) -> Result<Vec<Entry>> {
    let mut pages = Vec::new();
    let mut anchor = EntryAnchor::Latest;
    loop {
        let page = client
            .request(&ListEntries {
                thread,
                anchor,
                limit: Some(limit),
            })
            .await?;
        let before = page.before;
        pages.push(page);
        let Some(entry) = before else { break };
        anchor = EntryAnchor::Before { entry };
    }
    let mut entries = Vec::new();
    for page in pages.iter().rev() {
        entries.extend(page.entries.iter().cloned());
    }
    Ok(entries)
}

pub fn record_entry_ids(committed: &mut Vec<EntryId>, entries: &[Entry]) {
    for entry in entries {
        if !committed.contains(&entry.id) {
            committed.push(entry.id);
        }
    }
}

pub fn meta_tool_entry(entries: &[Entry]) -> Option<&Entry> {
    entries.iter().find(|entry| {
        let EntryData::Transcript(transcript) = &entry.data else {
            return false;
        };
        matches!(&transcript.body, Body::Tool(tool) if tool.id == "meta-tool")
    })
}

pub async fn wait_file(path: &Path) -> Result<()> {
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

pub async fn wait_pending_request(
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
pub fn live_tool<'a>(live: Option<&'a LiveTurn>, id: &str) -> Option<&'a ToolCall> {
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
pub fn tool_calls<'a>(entries: &'a [Entry], id: &str) -> Vec<&'a ToolCall> {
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
            EntryData::Prompt { .. }
            | EntryData::Run(_)
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => None,
        })
        .collect()
}

/// Polls `thread`'s state until `ready` holds.
pub async fn wait_state(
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

/// A pseudo-terminal for driving the TUI as a person would.
#[cfg(feature = "tui")]
pub struct Pty {
    pub master: fs::File,
    pub slave: PathBuf,
}

#[cfg(feature = "tui")]
impl Pty {
    pub fn open(columns: u16, rows: u16) -> Result<Self> {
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

    pub fn terminal(&self) -> Result<Stdio> {
        Ok(fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.slave)?
            .into())
    }

    /// Everything the program writes, read on a thread until it closes the
    /// terminal.
    pub fn screen(&self) -> Result<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>> {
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

    pub fn type_keys(&self, keys: &[u8]) -> Result<()> {
        use std::io::Write as _;

        (&self.master).write_all(keys)?;
        Ok(())
    }
}

/// Reads `screen` into `seen` until it shows `wanted`.
#[cfg(feature = "tui")]
pub async fn until_shown(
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

/// A change to the select option `id`.
pub fn select_option(id: &str, value: &str) -> OptionChange {
    OptionChange {
        option: id.to_owned(),
        value: OptionValue::Select(value.to_owned()),
    }
}
