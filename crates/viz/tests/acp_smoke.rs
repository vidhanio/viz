//! Exercise the real server and client across the ACP process boundary.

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
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, Command},
    time,
};
use viz_client::{
    Change, Client, Endpoint, Error, HydrateThreadState, PeerIdentity, SessionEvent, SessionHandle,
    Submission, SubmissionOutcome,
    placement::LaunchSettings,
    protocol::{
        AnswerRequest, Body, CancelDelivery, CapacityWait, ChildThread, ConfigureThread,
        ContentVariant, CreateProject, DefaultCheckout, DelegateThread, DeleteThread,
        DirectoryEdit, Entry, EntryAnchor, EntryData, FormValue, Harness, HarnessOptions,
        IdempotencyKey, ImportSession, JournalCursor, LaunchThread, Launched, ListChildren,
        ListEntries, ListEnvironments, ListHarnessSessions, ListHarnesses, ListQueue, ListRequests,
        ListThreads, LiveTurn, OptionChange, OptionRole, OptionValue, PROTOCOL_VERSION, Patch,
        Placement, ProjectSettingsPatch, Prompt, PromptRef, ReadChild, ReadThreadState,
        ReleaseQueue, RemoveQueuedInput, RequestAnswer, RequestBody, RequestBodyView, RetrySetup,
        RunEnd, RunFailureCertainty, RunFailureReason, RunId, RunState, RunStatus, SendInput,
        SetupFailureReason, StopReason, StopScope, StopThread, StreamId, ThreadChange, ThreadId,
        ThreadState, ThreadStatus, ToolCall, TranscriptEntry, UpdateProject, UpdateThread,
        WaitThread, Watch, WatchPage, WorktreeTarget, limits, rpc::ErrorCode,
    },
};

/// An isolated viz daemon whose state survives restarts within one test.
struct Daemon {
    root: tempfile::TempDir,
    config: PathBuf,
    socket: PathBuf,
    database: PathBuf,
}

impl Daemon {
    fn new() -> Result<Self> {
        Self::named("smoke")
    }

    fn named(environment: &str) -> Result<Self> {
        Self::setup(environment, "", "", false)
    }

    /// A daemon with one harness that exits until `fixed` exists, for setup
    /// failure and retry tests.
    fn broken() -> Result<Self> {
        Self::setup("broken", "", "", true)
    }

    /// A daemon with extra server and harness configuration, such as quota
    /// groups and the harness's group assignment.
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
        let socket = root.path().join("viz.sock");
        let state = root.path().join("state");
        let database = state.join(environment).join("workspace.sqlite3");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
        let config = root.path().join("config.toml");
        let mut contents = format!(
            "[server]\nenvironment = \"{environment}\"\nsocket = {}\nstate_dir = {}\ncwd = {}\n{server_extra}",
            toml_string(&socket)?,
            toml_string(&state)?,
            toml_string(root.path())?,
        );
        let _ = write!(
            contents,
            "[server.harnesses.echo]\ncommand = \"python3\"\nargs = [ {} ]\n{harness_extra}",
            toml_string(&fixture)?,
        );
        if broken {
            contents.push_str(
                "[server.harnesses.missing]\ncommand = \"/nonexistent/viz-missing-harness\"\n",
            );
            let script = root.path().join("broken-harness.sh");
            fs::write(
                &script,
                "#!/bin/sh\nprintf 'attempt\\n' >> \"$1\"\n\
                 if [ -e \"$2\" ]; then exec python3 \"$3\"; fi\n\
                 if [ -e \"$4\" ]; then sleep 5; fi\nexit 1\n",
            )?;
            let _ = write!(
                contents,
                "[server.harnesses.broken]\ncommand = \"sh\"\nargs = [ {}, {}, {}, {}, {} ]\n",
                toml_string(&script)?,
                toml_string(&root.path().join("attempts"))?,
                toml_string(&root.path().join("fixed"))?,
                toml_string(&fixture)?,
                toml_string(&root.path().join("stall"))?,
            );
        }
        fs::write(&config, contents)?;
        Ok(Self {
            root,
            config,
            socket,
            database,
        })
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::Unix {
            path: self.socket.clone(),
        }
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

    async fn cli_status(&self, args: &[&str]) -> Result<std::process::Output> {
        Command::new(env!("CARGO_BIN_EXE_viz"))
            .args(args)
            .env_clear()
            .env("VIZ_SOCKET", &self.socket)
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path())
            .stdin(Stdio::null())
            .output()
            .await
            .context("running the viz CLI")
    }

    fn command(&self) -> Result<Command> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_viz"));
        command
            .arg("server")
            .arg("--config")
            .arg(&self.config)
            .env_clear()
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

    const fn hello(&self) -> &viz_client::protocol::Hello {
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
        state: &mut viz_client::protocol::ThreadState,
    ) -> viz_client::Result<()> {
        state
            .hydrate_thread_state(&self.connection.client, thread)
            .await
    }

    async fn start_session(&mut self, selected: Option<ThreadId>) -> Result<()> {
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let handle = SessionHandle::start(Ok(self.endpoint.clone()), selected, move |event| {
            let _ = events.send(event);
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
                _ => {}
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
                _ => {}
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
                _ => {}
            }
        }
    }

    async fn recv(&mut self) -> Option<Change> {
        self.session.as_mut()?.recv_change().await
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
                _ => {}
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
    _handle: SessionHandle,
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
            let _ = events.send(event);
            if connected && !callback_delayed.swap(true, Ordering::SeqCst) {
                while !callback_gate.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }
        });
        (
            Self {
                _handle: handle,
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
            request_id: Some(key.clone()),
            prompt: Some(Prompt::new("first prompt")),
            ..LaunchThread::default()
        };
        let (launched, replayed) =
            tokio::try_join!(client.request(&launch), client.request(&launch))?;
        ensure!(replayed == launched, "two launches committed under one key");
        let thread = launched.thread;
        let run = launched.run.context("launch did not create a run")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: first prompt");

        let held = daemon.root.path().join("receipt-held");
        let input = SendInput {
            thread,
            prompt: Some(Prompt::new(format!("hold {}", held.display()))),
            request_id: Some(key.clone()),
        };
        let sent = client.request(&input).await?;
        ensure!(
            client.request(&input).await? == sent,
            "retry enqueued a second send"
        );
        while !held.with_extension("started").exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let cancel = StopThread {
            thread,
            scope: StopScope::All,
            request_id: Some(key),
        };
        let stopped = client.request(&cancel).await?;
        ensure!(stopped.run == Some(sent.run));
        ensure!(client.request(&cancel).await? == stopped);
        fs::write(&held, [])?;
        let waited = client
            .request(&WaitThread {
                thread,
                run: Some(sent.run),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(matches!(
            waited.run.map(|run| run.state),
            Some(RunState::Cancelled)
        ));

        let newer = daemon.root.path().join("receipt-newer");
        let run = send(&client, thread, &format!("hold {}", newer.display())).await?;
        while !newer.with_extension("started").exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        ensure!(
            client.request(&cancel).await? == stopped,
            "the earlier stop returned a different receipt"
        );
        fs::write(&newer, [])?;
        ensure!(
            wait_answer(&client, thread, run).await? == format!("echo: hold {}", newer.display()),
            "replaying the old stop affected a newer turn"
        );

        stop(&mut server).await?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        ensure!(
            client.request(&launch).await? == launched,
            "launch receipt lost after restart"
        );
        ensure!(
            client.request(&input).await? == sent,
            "send receipt lost after restart"
        );

        ensure!(
            client.request(&cancel).await? == stopped,
            "stop receipt lost after restart"
        );

        check_receipt_scopes(&daemon.endpoint(), &launch, launched).await?;
        reject_changed_submissions(&client, launch, input, cancel).await
    })
    .await;
    stop(&mut server).await?;
    result.context("submission receipts test timed out")?
}

async fn check_receipt_scopes(
    endpoint: &Endpoint,
    launch: &LaunchThread,
    launched: Launched,
) -> Result<()> {
    let peer = PeerIdentity {
        source: "receipt-peer",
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
            child: Some(ThreadId::new()),
            parent: Some(ThreadId::new()),
            request_id: launch.request_id.clone(),
            ..LaunchThread::default()
        })
        .await?;
    ensure!(
        delegated.thread != launched.thread,
        "the peer used the operator's receipt"
    );
    Ok(())
}

async fn reject_changed_submissions(
    client: &TestClient,
    launch: LaunchThread,
    input: SendInput,
    cancel: StopThread,
) -> Result<()> {
    let changed_launch = LaunchThread {
        prompt: None,
        ..launch
    };
    let changed_send = SendInput {
        prompt: None,
        ..input
    };
    let changed_stop = StopThread {
        scope: StopScope::Turn,
        ..cancel
    };
    for rejection in [
        client.request(&changed_launch).await.err(),
        client.request(&changed_send).await.err(),
        client.request(&changed_stop).await.err(),
    ] {
        ensure!(
            matches!(
                rejection,
                Some(Error::Rpc {
                    code: ErrorCode::INVALID_PARAMS,
                    ..
                })
            ),
            "a key was reused for different input: {rejection:?}"
        );
    }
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
    run: viz_client::protocol::RunId,
) -> Result<(viz_client::protocol::Run, RunEnd)> {
    let outcome = client
        .request(&WaitThread {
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
            _ => None,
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
        let pipelined = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\
             \"params\":{{\"protocol\":{PROTOCOL_VERSION}}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"environments.list\",\
             \"params\":{{}}}}\n"
        );
        stream.write_all(pipelined.as_bytes()).await?;
        let mut reader = BufReader::new(stream);
        let mut hello_reply = String::new();
        let mut list_reply = String::new();
        reader.read_line(&mut hello_reply).await?;
        reader.read_line(&mut list_reply).await?;
        ensure!(
            hello_reply.contains(r#""environment":"smoke""#)
                && list_reply.contains(r#""environments""#),
            "pipelined bytes were lost: {hello_reply:?} {list_reply:?}"
        );

        // Reject both older and newer wire versions before any session.
        for version in [PROTOCOL_VERSION + 1, PROTOCOL_VERSION - 1] {
            let mut stream = tokio::net::UnixStream::connect(&daemon.socket).await?;
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"hello","params":{{"protocol":{version}}}}}"#
            );
            stream.write_all(request.as_bytes()).await?;
            stream.write_all(b"\n").await?;
            let mut reader = BufReader::new(stream);
            let mut response = String::new();
            reader.read_line(&mut response).await?;
            ensure!(
                response.contains(r#""code":-32602"#)
                    && response.contains(r#""reason":"protocol""#)
                    && response.contains(&format!(r#""server":{PROTOCOL_VERSION}"#)),
                "protocol {version} was not refused at the hello: {response}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("handshake test timed out")?
}

/// A reply whose header cannot be parsed closes the connection, so its caller
/// gets an error instead of waiting forever.
#[tokio::test]
async fn an_unreadable_reply_fails_the_call() -> Result<()> {
    let root = tempfile::tempdir()?;
    let socket = root.path().join("malformed.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut lines = BufReader::new(stream);
        let mut hello = String::new();
        lines.read_line(&mut hello).await?;
        let reply = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{{\"protocol\":{PROTOCOL_VERSION},\
             \"version\":\"test\",\"environment\":\"fake\",\
             \"host\":\"00000000-0000-0000-0000-000000000000\"}}}}\n"
        );
        lines.write_all(reply.as_bytes()).await?;
        let mut call = String::new();
        lines.read_line(&mut call).await?;
        lines.write_all(b"{\"id\":1\n").await?;
        Ok::<_, anyhow::Error>(())
    });
    let endpoint = Endpoint::Unix { path: socket };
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

/// Closing stdin after pipelined requests drains their replies before the
/// stdio bridge exits.
#[tokio::test]
async fn stdio_bridge_drains_replies_after_stdin_eof() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let mut command = daemon.command()?;
        command
            .arg("stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let mut stdin = child.stdin.take().context("stdio child has no stdin")?;
        let requests = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\
             \"params\":{{\"protocol\":{PROTOCOL_VERSION}}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"environments.list\",\
             \"params\":{{}}}}\n"
        );
        stdin.write_all(requests.as_bytes()).await?;
        drop(stdin);
        let output = child.wait_with_output().await?;
        ensure!(
            output.status.success(),
            "stdio bridge failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        ensure!(
            stdout.contains(r#""environment":"smoke""#) && stdout.contains(r#""environments""#),
            "stdio bridge dropped a reply: {stdout:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("stdio bridge test timed out")?
}

/// A clean EOF keeps serving accepted work until it answers, so a slow wait
/// still reaches its caller.
#[tokio::test]
async fn stdio_bridge_finishes_accepted_work_after_stdin_eof() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(15), async {
        let driver = connect(&mut server, &daemon.endpoint()).await?;
        let thread = driver.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("stdio-held");
        let started = daemon.root.path().join("stdio-held.started");
        send(&driver, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        let mut command = daemon.command()?;
        command
            .arg("stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let mut stdin = child.stdin.take().context("stdio child has no stdin")?;
        let requests = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\
             \"params\":{{\"protocol\":{PROTOCOL_VERSION}}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"thread.wait\",\
             \"params\":{{\"thread\":\"{thread}\",\"timeoutMs\":3000}}}}\n"
        );
        stdin.write_all(requests.as_bytes()).await?;
        drop(stdin);
        let output = child.wait_with_output().await?;
        fs::write(&release, "")?;
        ensure!(
            output.status.success(),
            "stdio bridge failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        ensure!(
            stdout.contains(r#""timedOut":true"#),
            "an accepted wait did not answer after EOF: {stdout:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("stdio EOF work test timed out")?
}

/// A whole blob upload and a download can overlap ordinary RPCs.
async fn transfer_attachment(driver: &TestClient, thread: ThreadId) -> Result<()> {
    let client = driver.requests();
    let list = ListThreads::default();
    let bytes = b"attachment data\n".repeat(40_000);
    let (blob, _) = tokio::try_join!(
        viz_client::content::stage_blob(&client, "fixture.txt", "text/plain", &bytes),
        driver.request(&list),
    )?;
    let id = blob.reference.blob.to_string();
    let mut prompt = Prompt::new("with attachment");
    prompt.append_reference(
        "fixture.txt",
        PromptRef::Attachment {
            id: id.clone(),
            name: "fixture.txt".into(),
            mime: "text/plain".into(),
        },
    );
    driver
        .request(&SendInput {
            thread,
            prompt: Some(prompt),
            request_id: None,
        })
        .await?;
    let (download, _) = tokio::try_join!(
        viz_client::content::attachment(
            &client,
            thread,
            &id,
            ContentVariant::Original,
            bytes.len()
        ),
        driver.request(&list),
    )?;
    ensure!(download.bytes == bytes, "the attachment changed in transit");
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

#[tokio::test]
async fn a_client_can_claim_a_staged_attachment_after_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let bytes = b"staged before restart";
        let requests = driver.requests();
        let blob =
            viz_client::content::stage_blob(&requests, "note.txt", "text/plain", bytes).await?;
        drop(driver);
        stop(&mut server).await?;
        server = daemon.spawn()?;

        let driver = connect(&mut server, &endpoint).await?;
        let id = blob.reference.blob.to_string();
        let mut prompt = Prompt::new("read this");
        prompt.append_reference(
            "note.txt",
            PromptRef::Attachment {
                id: id.clone(),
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
        let requests = driver.requests();
        let download = viz_client::content::attachment(
            &requests,
            launched.thread,
            &id,
            ContentVariant::Original,
            bytes.len(),
        )
        .await?;
        ensure!(download.bytes == bytes);
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("attachment was not claimed after restart")?
}

#[tokio::test]
async fn startup_finishes_blob_collection_before_accepting_the_digest_again() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let bytes = b"collect and upload again";
        let requests = driver.requests();
        let blob =
            viz_client::content::stage_blob(&requests, "note.txt", "text/plain", bytes).await?;
        let id = blob.reference.blob.as_str();
        let path = daemon
            .database
            .with_file_name("blobs")
            .join("sha256")
            .join(&id[..2])
            .join(id);
        drop(driver);
        stop(&mut server).await?;

        // Simulate a daemon stopped after committing collection and before
        // unlink.
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            let mut tx = db.begin().await?;
            sqlx::query("DELETE FROM blob_stages WHERE blob = ?1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM blobs WHERE id = ?1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO blob_collections (id) VALUES (?1)")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        server = daemon.spawn()?;
        let driver = connect(&mut server, &endpoint).await?;
        ensure!(!path.exists(), "the committed unlink was left pending");
        let requests = driver.requests();
        let staged =
            viz_client::content::stage_blob(&requests, "note.txt", "text/plain", bytes).await?;
        ensure!(staged == blob, "the same digest could not be staged again");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("interrupted blob collection did not settle")?
}

/// Editors show a pill's sigil; the wire and the harness see only its name.
/// A file arrives as a link labeled by its name and a skill as `$name`.
async fn pills_reach_the_harness_by_name(client: &TestClient, thread: ThreadId) -> Result<()> {
    use viz_client::draft::{DraftData, DraftPill, PillRef, encode};

    let text = "check @main.rs with $review";
    let pill = |label: &str, target| DraftPill {
        range: text.find(label).expect("label in text")..text.find(label).unwrap() + label.len(),
        reference: PillRef::new(target),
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
                "$review",
                PromptRef::Skill {
                    name: "review".into(),
                },
            ),
        ],
        ..DraftData::default()
    });
    ensure!(
        prompt.display_text() == "check main.rs with review",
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
        answer.starts_with("echo: check [main.rs](<file://") && answer.ends_with(" with $review"),
        "the harness saw {answer:?}"
    );
    Ok(())
}

async fn authentication_failure_is_recorded(client: &TestClient, thread: ThreadId) -> Result<()> {
    let run = send(client, thread, "auth-required").await?;
    let result = client
        .request(&WaitThread {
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

/// A harness learns its thread from its environment and the `viz` CLI from
/// its system prompt. Delegating twice through that CLI with one key makes
/// one task, whose result the parent reads by waiting; nothing is pushed into
/// the parent's conversation.
#[tokio::test]
async fn delegation_through_the_cli_is_read_not_pushed() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let run = send(&client, parent, "context").await?;
        let context = wait_answer(&client, parent, run).await?;
        ensure!(
            context == format!("echo: thread={parent} told=True"),
            "the harness was not told where it runs: {context:?}"
        );
        let run = send(&client, parent, "delegate").await?;
        wait_answer(&client, parent, run).await?;
        let listed = daemon
            .cli(&["agent", "list", "--json", "--parent", &parent.to_string()])
            .await?;
        let listed: serde_json::Value = serde_json::from_str(&listed)?;
        let [task] = listed.as_array().map(Vec::as_slice).unwrap_or_default() else {
            bail!("expected one task: {listed}");
        };
        let task = task["id"].as_str().context("listed task has no id")?;
        let waited = daemon.cli(&["agent", "wait", task]).await?;
        ensure!(
            waited.trim() == "echo: fixture child",
            "waiting did not print the child's answer: {waited:?}"
        );
        let entries = client
            .request(&ListEntries {
                thread: parent,
                anchor: EntryAnchor::Latest,
                limit: Some(50),
            })
            .await?
            .entries;
        let prompts = entries
            .iter()
            .filter(|entry| matches!(entry.data, EntryData::Prompt { .. }))
            .count();
        ensure!(
            prompts == 2
                && !entries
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

/// An SSH authentication failure is permanent and carries OpenSSH's stderr,
/// whether the gateway or a direct caller dials the peer.
#[tokio::test]
async fn peer_auth_failure_is_permanent_through_the_gateway() -> Result<()> {
    let origin = Daemon::new()?;
    let bin = origin.root.path().join("bin");
    fs::create_dir(&bin)?;
    let ssh = bin.join("ssh");
    fs::write(
        &ssh,
        "#!/bin/sh\nprintf 'Permission denied (publickey).\\n' >&2\nexit 255\n",
    )?;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
    let mut config = fs::read_to_string(&origin.config)?;
    config.push_str("\n[server.peers.peer]\nssh = \"fixture@peer\"\n");
    fs::write(&origin.config, config)?;
    let paths = std::iter::once(bin)
        .chain(env::split_paths(&env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    let mut server = origin
        .command()?
        .env("PATH", env::join_paths(paths)?)
        .spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        drop(connect(&mut server, &origin.endpoint()).await?);
        let error = Client::connect(&origin.endpoint(), Some("peer"))
            .await
            .expect_err("an unauthenticated peer was accepted");
        ensure!(
            error.is_permanent(),
            "authentication failure was retryable: {error}"
        );
        ensure!(
            matches!(
                &error,
                Error::Ssh { message, permanent: true }
                    if message.contains("Permission denied")
            ),
            "authentication failure lost its stderr: {error}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("peer authentication test timed out")?
}

/// A complete but malformed pre-handshake line means the remote command is
/// misconfigured, so it is reported as permanent instead of retried.
#[tokio::test]
async fn malformed_ssh_handshake_is_permanent() -> Result<()> {
    let origin = Daemon::new()?;
    let bin = origin.root.path().join("bin");
    fs::create_dir(&bin)?;
    let ssh = bin.join("ssh");
    fs::write(
        &ssh,
        "#!/bin/sh\nprintf 'not a handshake reply\\n'\nsleep 30\n",
    )?;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
    let mut config = fs::read_to_string(&origin.config)?;
    config.push_str("\n[server.peers.peer]\nssh = \"fixture@peer\"\n");
    fs::write(&origin.config, config)?;
    let paths = std::iter::once(bin)
        .chain(env::split_paths(&env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    let mut server = origin
        .command()?
        .env("PATH", env::join_paths(paths)?)
        .spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let gateway = connect(&mut server, &origin.endpoint()).await?;
        let error = Client::connect(&origin.endpoint(), Some("peer"))
            .await
            .expect_err("a malformed handshake was accepted");
        ensure!(
            error.is_permanent(),
            "a malformed SSH handshake was retryable: {error}"
        );
        ensure!(
            matches!(
                &error,
                Error::Ssh { message, permanent: true }
                    if message.contains("invalid handshake")
            ),
            "the malformed handshake lost its classification: {error}"
        );
        drop(gateway);
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("malformed SSH handshake test timed out")?
}

/// A selected remote environment proxies calls, but its catalog comes from the
/// gateway, and the gateway refuses a peer that answers as another environment.
#[tokio::test]
async fn a_proxied_client_uses_the_gateway_catalog() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let bin = origin.root.path().join("bin");
    fs::create_dir(&bin)?;
    let ssh = bin.join("ssh");
    fs::write(
        &ssh,
        "#!/bin/sh\nexec \"$VIZ_TEST_BINARY\" server --config \"$VIZ_TEST_PEER\" stdio\n",
    )?;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
    let mut config = fs::read_to_string(&origin.config)?;
    config.push_str(
        "\n[server.peers.peer]\nssh = \"fixture@peer\"\n\
         [server.peers.alias]\nssh = \"fixture@peer\"\n",
    );
    fs::write(&origin.config, config)?;
    let paths = std::iter::once(bin)
        .chain(env::split_paths(&env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    let mut server = origin
        .command()?
        .env("PATH", env::join_paths(paths)?)
        .env("VIZ_TEST_BINARY", env!("CARGO_BIN_EXE_viz"))
        .env("VIZ_TEST_PEER", &peer.config)
        .spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let gateway = connect(&mut server, &origin.endpoint()).await?;
        let remote = Client::connect(&origin.endpoint(), Some("peer")).await?;
        ensure!(
            remote.hello.environment == "peer",
            "proxy reached the wrong server"
        );
        let list = remote.client.request(&ListEnvironments {}).await?;
        ensure!(
            list.environments
                .iter()
                .any(|environment| environment.id == "smoke")
                && list
                    .environments
                    .iter()
                    .any(|environment| environment.id == "alias"),
            "the catalog was answered by the peer instead of the gateway: {:?}",
            list.environments
        );
        // The proxy must preserve bytes read alongside the gateway hello too:
        // write the handshake and a peer-served call in the same packet.
        let mut stream = tokio::net::UnixStream::connect(&origin.socket).await?;
        let requests = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\
             \"params\":{{\"protocol\":{PROTOCOL_VERSION},\"environment\":\"peer\"}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"threads.list\",\"params\":{{}}}}\n"
        );
        stream.write_all(requests.as_bytes()).await?;
        let mut reader = BufReader::new(stream);
        let mut hello_reply = String::new();
        let mut list_reply = String::new();
        reader.read_line(&mut hello_reply).await?;
        reader.read_line(&mut list_reply).await?;
        ensure!(
            hello_reply.contains(r#""environment":"peer""#) && list_reply.contains(r#""threads""#),
            "the proxy dropped bytes buffered after its hello: \
             {hello_reply:?} {list_reply:?}"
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
    result.context("gateway catalog test timed out")?
}

/// Closing a proxied client reaches the peer as EOF through SSH, rather than
/// leaving the transport input owned and the remote session alive.
#[tokio::test]
async fn ssh_proxy_propagates_client_eof_to_the_peer() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let bin = origin.root.path().join("bin");
    fs::create_dir(&bin)?;
    let ssh = bin.join("ssh");
    // Forward the handshake and traffic through a pipeline whose left side
    // records EOF. If shutdown leaves the SSH input owned, the marker never
    // appears even though the proxied client has closed.
    fs::write(
        &ssh,
        "#!/bin/sh\n\
         { while IFS= read -r line; do printf '%s\\n' \"$line\"; done; \
           : > \"$VIZ_TEST_EOF_MARKER\"; } | \
         exec \"$VIZ_TEST_BINARY\" server --config \"$VIZ_TEST_PEER\" stdio\n",
    )?;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
    let mut config = fs::read_to_string(&origin.config)?;
    config.push_str("\n[server.peers.peer]\nssh = \"fixture@peer\"\n");
    fs::write(&origin.config, config)?;
    let paths = std::iter::once(bin)
        .chain(env::split_paths(&env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    let marker = origin.root.path().join("ssh-eof");
    let mut server = origin
        .command()?
        .env("PATH", env::join_paths(paths)?)
        .env("VIZ_TEST_BINARY", env!("CARGO_BIN_EXE_viz"))
        .env("VIZ_TEST_PEER", &peer.config)
        .env("VIZ_TEST_EOF_MARKER", &marker)
        .spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let gateway = connect(&mut server, &origin.endpoint()).await?;
        let remote = Client::connect(&origin.endpoint(), Some("peer")).await?;
        ensure!(
            remote.hello.environment == "peer",
            "proxy reached the wrong server"
        );
        remote.client.request(&ListThreads::default()).await?;
        drop(remote);
        let deadline = time::Instant::now() + Duration::from_secs(10);
        while !marker.exists() {
            ensure!(
                time::Instant::now() < deadline,
                "the peer transport never saw EOF after the proxied client closed"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        drop(gateway);
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("SSH proxy EOF test timed out")?
}

/// The child ID returned while the peer host is unreachable is the ID the
/// peer eventually stores. A follow-up reuses it while the earlier run remains
/// readable.
#[tokio::test]
async fn a_pending_remote_child_keeps_one_thread_id() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let bin = origin.root.path().join("bin");
    fs::create_dir(&bin)?;
    let ssh = bin.join("ssh");
    fs::write(
        &ssh,
        // The peer host is unreachable until `up` exists, as ssh reports it.
        "#!/bin/sh\n[ -e \"$VIZ_TEST_PEER_UP\" ] || exit 255\n\
         exec \"$VIZ_TEST_BINARY\" server --config \"$VIZ_TEST_PEER\" stdio\n",
    )?;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
    let up = peer.root.path().join("up");
    let mut config = fs::read_to_string(&origin.config)?;
    config.push_str("\n[server.peers.peer]\nssh = \"fixture@peer\"\n");
    fs::write(&origin.config, config)?;

    let paths = std::iter::once(bin)
        .chain(env::split_paths(&env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    let mut server = origin
        .command()?
        .env("PATH", env::join_paths(paths)?)
        .env("VIZ_TEST_BINARY", env!("CARGO_BIN_EXE_viz"))
        .env("VIZ_TEST_PEER", &peer.config)
        .env("VIZ_TEST_PEER_UP", &up)
        .spawn()?;

    time::timeout(Duration::from_secs(70), async {
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let delegate = |thread, text: &str, key: &str| -> Result<DelegateThread> {
            Ok(DelegateThread {
                parent,
                title: Some("Remote child".into()),
                text: text.into(),
                environment: Some("peer".into()),
                placement: Placement::default(),
                thread,
                attachments: Vec::new(),
                request_id: Some(IdempotencyKey::try_from(key.to_owned())?),
            })
        };
        let first = delegate(None, "first delivery", "first-delivery")?;
        let pending = client.request(&first).await?;
        ensure!(!pending.started && pending.status == RunStatus::Queued);
        ensure!(client.request(&first).await?.id == pending.id);

        let mut owner = peer.spawn()?;
        let peer_client = connect(&mut owner, &peer.endpoint()).await?;
        fs::write(&up, "")?;
        let id = pending.id;
        let waited = origin
            .cli(&["agent", "wait", "--json", &id.to_string()])
            .await?;
        let landed: ChildThread = serde_json::from_str(&waited)?;
        ensure!(landed.id == id && landed.result.as_deref() == Some("echo: first delivery"));
        let run = landed.run.context("delivery has no run id")?;
        let threads = peer_client.request(&ListThreads::default()).await?.threads;
        ensure!(threads.iter().any(|child| {
            child.id == id
                && child.parent == Some(parent)
                && child.parent_environment.as_deref() == Some("smoke")
        }));

        let next = client
            .request(&delegate(Some(id), "second delivery", "second-delivery")?)
            .await?;
        ensure!(next.id == id);
        let waited = origin.cli(&["agent", "wait", &id.to_string()]).await?;
        ensure!(waited.trim() == "echo: second delivery");
        let earlier = client
            .request(&ReadChild {
                thread: id,
                run: Some(run),
            })
            .await?;
        ensure!(earlier.result.as_deref() == Some("echo: first delivery"));
        ensure!(
            client
                .request(&ListChildren {
                    parent: Some(parent)
                })
                .await?
                .children
                .len()
                == 1
        );
        ensure!(
            peer_client
                .request(&ListThreads::default())
                .await?
                .threads
                .len()
                == 1
        );
        stop(&mut owner).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("remote delegation test timed out")??;
    stop(&mut server).await
}

/// The owner commits the launch but the bridge drops the reply. Cancellation
/// must remain pending until it has reached the already-running child.
#[tokio::test]
async fn cancelling_after_a_lost_launch_reply_stops_the_remote_child() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/drop_launch_reply.py");
    let dropped = origin.root.path().join("dropped");
    let resume = origin.root.path().join("resume");
    let release = peer.root.path().join("release");
    let started = peer.root.path().join("release.started");
    let bin = origin.root.path().join("bin");
    fs::create_dir(&bin)?;
    let ssh = bin.join("ssh");
    fs::write(&ssh, "#!/bin/sh\nexec python3 \"$VIZ_TEST_BRIDGE\"\n")?;
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
    let mut config = fs::read_to_string(&origin.config)?;
    config.push_str("\n[server.peers.peer]\nssh = \"fixture@peer\"\n");
    fs::write(&origin.config, config)?;
    let paths = std::iter::once(bin)
        .chain(env::split_paths(&env::var_os("PATH").unwrap()))
        .collect::<Vec<_>>();
    let mut owner = peer.spawn()?;
    let mut server = origin
        .command()?
        .env("PATH", env::join_paths(paths)?)
        .env("VIZ_TEST_BRIDGE", fixture)
        .env("VIZ_TEST_PEER_SOCKET", &peer.socket)
        .env("VIZ_TEST_DROPPED", &dropped)
        .env("VIZ_TEST_RESUME", &resume)
        .spawn()?;

    time::timeout(Duration::from_secs(35), async {
        let peer_client = connect(&mut owner, &peer.endpoint()).await?;
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let child = client
            .request(&DelegateThread {
                parent,
                text: format!("hold {}", release.display()),
                title: None,
                environment: Some("peer".into()),
                placement: Placement::default(),
                thread: None,
                attachments: Vec::new(),
                request_id: None,
            })
            .await?;
        ensure!(!child.started && child.status == RunStatus::Queued);
        ensure!(fs::read_to_string(&dropped)? == child.id.to_string());
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        origin
            .cli(&["agent", "cancel", &child.id.to_string()])
            .await?;
        // Leave the link down past one retry. The origin cannot settle yet.
        time::sleep(Duration::from_millis(1_200)).await;
        let pending = client
            .request(&ReadChild {
                thread: child.id,
                run: None,
            })
            .await?;
        ensure!(pending.status == RunStatus::Queued);
        fs::write(&resume, "")?;
        loop {
            let state = client
                .request(&ReadChild {
                    thread: child.id,
                    run: None,
                })
                .await?;
            if state.started {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        fs::write(&release, "")?;
        let result = origin
            .cli(&["agent", "wait", "--json", &child.id.to_string()])
            .await?;
        let cancelled: ChildThread = serde_json::from_str(&result)?;
        ensure!(cancelled.status == RunStatus::Cancelled);
        let run = peer_client
            .request(&WaitThread {
                thread: child.id,
                run: cancelled.run,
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

/// Cancellation can arrive before the owner executes a delayed delivery.
#[tokio::test]
async fn an_owner_cancellation_fences_a_late_launch_and_follow_up() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(15), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let child = ThreadId::new();
        let key = IdempotencyKey::try_from("late-launch".to_owned())?;
        let cancel = CancelDelivery {
            thread: child,
            parent,
            request_id: key.clone(),
        };
        ensure!(client.request(&cancel).await?.launched.is_none());
        let late = LaunchThread {
            child: Some(child),
            parent: Some(parent),
            request_id: Some(key),
            prompt: Some(Prompt::new("do not start")),
            ..LaunchThread::default()
        };
        ensure!(client.request(&late).await.is_err());
        ensure!(
            client
                .request(&ReadThreadState { thread: child })
                .await
                .is_err()
        );

        let child = client
            .request(&LaunchThread {
                parent: Some(parent),
                ..LaunchThread::default()
            })
            .await?
            .thread;
        let key = IdempotencyKey::try_from("late-follow-up".to_owned())?;
        let cancel = CancelDelivery {
            thread: child,
            parent,
            request_id: key.clone(),
        };
        ensure!(client.request(&cancel).await?.launched.is_none());
        ensure!(
            client
                .request(&SendInput {
                    thread: child,
                    request_id: Some(key),
                    prompt: Some(Prompt::new("do not send"))
                })
                .await
                .is_err()
        );
        // A new request can still use the thread after that delivery is fenced.
        let run = send(&client, child, "continue normally").await?;
        ensure!(wait_answer(&client, child, run).await? == "echo: continue normally");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("delegation fence test timed out")?
}

/// A child's question ends the parent's wait, and the parent answers it
/// through its task.
#[tokio::test]
async fn a_subagent_question_is_seen_and_answered_from_the_parent() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let spawned = daemon
            .cli(&["agent", "spawn", "--parent", &parent.to_string(), "ask"])
            .await?;
        let task = spawned
            .lines()
            .next()
            .context("spawn printed nothing")?
            .to_owned();
        let waited = daemon.cli_status(&["agent", "wait", &task]).await?;
        ensure!(
            !waited.status.success()
                && String::from_utf8_lossy(&waited.stderr).contains("Which colour?"),
            "wait did not stop on the question: {waited:?}"
        );
        let shown = daemon
            .cli(&["agent", "list", "--parent", &parent.to_string()])
            .await?;
        ensure!(shown.contains("question"), "list hid the question: {shown}");
        daemon.cli(&["agent", "answer", &task, "teal"]).await?;
        let result = daemon.cli(&["agent", "wait", &task]).await?;
        ensure!(
            result.trim() == "echo: colour teal",
            "the child did not get the answer: {result:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("question test timed out")?
}

/// Cancelling a running subagent through the CLI stops its child.
#[tokio::test]
async fn cancelling_a_subagent_through_the_cli_stops_its_child() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let spawned = daemon
            .cli(&[
                "agent",
                "spawn",
                "--json",
                "--parent",
                &parent.to_string(),
                &format!("hold {}", release.display()),
            ])
            .await?;
        let task: serde_json::Value = serde_json::from_str(&spawned)?;
        let task = task["id"]
            .as_str()
            .context("spawn printed no child thread ID")?
            .to_owned();
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        daemon.cli(&["agent", "cancel", &task]).await?;
        fs::write(&release, "")?;
        let waited = daemon.cli(&["agent", "wait", "--json", &task]).await?;
        let waited: serde_json::Value = serde_json::from_str(&waited)?;
        ensure!(
            waited["status"] == "cancelled",
            "task did not cancel: {waited}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("cancel test timed out")?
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
        let spawned = daemon
            .cli(&[
                "agent",
                "spawn",
                "--json",
                "--parent",
                &parent.to_string(),
                &format!("hold {}", release.display()),
            ])
            .await?;
        let task: serde_json::Value = serde_json::from_str(&spawned)?;
        let task = task["id"]
            .as_str()
            .context("spawn printed no child thread ID")?
            .to_owned();
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        daemon.cli(&["thread", "send", &task, "follow up"]).await?;
        fs::write(&release, "")?;
        let waited = daemon.cli(&["agent", "wait", "--json", &task]).await?;
        let waited: serde_json::Value = serde_json::from_str(&waited)?;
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

/// Input sent while a turn is stuck in a long command waits in the thread's
/// queue in send order, can be removed until it starts, and runs once the turn
/// lets go.
#[tokio::test]
async fn steered_inputs_queue_until_the_turn_stops() -> Result<()> {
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

        let first = send(&client, thread, "first").await?;
        let second = send(&client, thread, "second").await?;
        let third = send(&client, thread, "third").await?;
        ensure!(
            queued(&client, thread).await? == [first, second, third],
            "steered inputs did not wait in send order"
        );

        let removed = client
            .request(&RemoveQueuedInput {
                thread,
                run: second,
            })
            .await?;
        ensure!(
            removed.run == second && removed.prompt.text == "second",
            "removing a queued input did not return it: {removed:?}"
        );
        ensure!(
            queued(&client, thread).await? == [first, third],
            "the removed input stayed queued"
        );
        ensure!(
            client
                .request(&RemoveQueuedInput {
                    thread,
                    run: second
                })
                .await
                .is_err(),
            "removing an input twice succeeded"
        );

        fs::write(&release, "")?;
        let answer = wait_answer(&client, thread, first).await?;
        ensure!(
            answer == "echo: first",
            "the first queued input ran as {answer:?}"
        );
        let answer = wait_answer(&client, thread, third).await?;
        ensure!(
            answer == "echo: third",
            "the last queued input ran as {answer:?}"
        );
        ensure!(
            queued(&client, thread).await?.is_empty(),
            "the queue did not drain"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("queue test timed out")?
}

async fn wait_pending_state(
    client: &mut TestClient,
    thread: ThreadId,
) -> Result<viz_client::protocol::ThreadState> {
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
    use viz_client::protocol::{Attention, WatchWorkspace, WorkspaceChange};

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
            stream: StreamId(42),
            since: None,
            next: false,
        };
        let WatchPage::Baseline { cursor, state, .. } = client.request(&directory).await? else {
            bail!("missing directory baseline");
        };
        ensure!(state.iter().any(|change| matches!(
            change,
            WorkspaceChange::ThreadUpsert { thread: summary }
                if summary.id == thread && summary.attention == Some(Attention::Question)
        )));

        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            // Saving the answer succeeds, but the writer's commit fails after
            // the deferred constraint is checked. The effect must not have run.
            sqlx::raw_sql(
                "CREATE TABLE answer_test_parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE answer_test_child (
                     parent INTEGER REFERENCES answer_test_parent(id) DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER fail_answer_commit AFTER UPDATE OF pending ON run_requests
                 WHEN OLD.pending = 1 AND NEW.pending = 0
                 BEGIN INSERT INTO answer_test_child VALUES (1); END;",
            )
            .execute(&mut db)
            .await?;
        }
        let answer = |colour: &str| AnswerRequest {
            thread,
            request,
            answer: RequestAnswer::Accept {
                fields: BTreeMap::from([("colour".into(), FormValue::Text(colour.into()))]),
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
                }) if message.contains("FOREIGN KEY constraint failed")
            ),
            "expected the deferred constraint to reject the commit, got {rejected:?}"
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
        let WatchPage::Replay { changes, .. } = client
            .request(&WatchWorkspace {
                since: Some(cursor),
                ..directory
            })
            .await?
        else {
            bail!("missing directory changes after answering");
        };
        ensure!(
            changes.iter().any(|change| matches!(
                change,
                WorkspaceChange::ThreadUpsert { thread: summary }
                    if summary.id == thread
                        && summary.status == ThreadStatus::Working
                        && summary.attention.is_none()
            )),
            "answering should clear directory attention before the run ends"
        );
        fs::write(release, "")?;
        ensure!(
            wait_answer(&client, thread, run).await? == "echo: colour blue",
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
                    fields: BTreeMap::from([("colour".into(), FormValue::Text("teal".into()))]),
                },
                on_behalf_of: None,
            })
            .await?;
        ensure!(matches!(
            answered.state,
            viz_client::protocol::RequestState::Answered { .. }
        ));
        fs::write(ready, "")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: colour teal");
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
        let RequestBody::Question { schema, .. } = &body;
        ensure!(
            schema["properties"]["answer"]["description"]
                .as_str()
                .is_some_and(|description| description.len() > 1_000_000),
            "the content-plane read lost the original schema"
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

/// Fills a thread's queue past the old 256 KiB state budget. Each input is a
/// held turn, so one that starts cannot finish while later pages are read.
async fn queue_past_budget(
    client: &TestClient,
    thread: ThreadId,
    root: &Path,
) -> Result<Vec<viz_client::protocol::RunId>> {
    let requests = client.requests();
    let mut sent = Vec::new();
    for batch in (0..500).collect::<Vec<_>>().chunks(30) {
        let mut jobs = tokio::task::JoinSet::new();
        for &index in batch {
            let client = requests.clone();
            let text = format!("hold {}/queued-{index} {}", root.display(), "x".repeat(450));
            jobs.spawn(async move {
                client
                    .request(&SendInput {
                        thread,
                        prompt: Some(Prompt::new(text)),
                        request_id: None,
                    })
                    .await
                    .map(|sent| sent.run)
            });
        }
        while let Some(result) = jobs.join_next().await {
            sent.push(result.context("queue send task")??);
        }
    }
    // A turn that ended between the last two sends can leave the queue
    // momentarily unclaimed; one more input kicks the worker.
    sent.push(send(client, thread, "hold kick").await?);
    sent.sort_unstable();
    sent.dedup();
    Ok(sent)
}

/// Stops the running turn until the server reports the queue held, pinning it
/// for the reads that follow.
async fn hold_queue(
    client: &TestClient,
    thread: ThreadId,
) -> Result<viz_client::protocol::ThreadState> {
    let mut state = client.request(&ReadThreadState { thread }).await?.state;
    for _ in 0..300 {
        if !state.queue.is_empty() && !state.held {
            client
                .request(&StopThread {
                    thread,
                    scope: StopScope::Turn,
                    request_id: None,
                })
                .await?;
        }
        if state.held && !state.queue.is_empty() {
            break;
        }
        time::sleep(Duration::from_millis(10)).await;
        state = client.request(&ReadThreadState { thread }).await?.state;
    }
    Ok(state)
}

/// Every queued input beyond the state page has a cursor and can be read,
/// including its original prompt, without first dequeuing it.
#[tokio::test]
async fn queued_inputs_beyond_the_state_page_are_reachable() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("queue-release");
        let started = daemon.root.path().join("queue-release.started");
        send(&client, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        // Fill the queue past the old 256 KiB budget, then hold it so the
        // pages cannot change under the test.
        let sent = queue_past_budget(&client, thread, daemon.root.path()).await?;
        let state = hold_queue(&client, thread).await?;
        ensure!(
            state.queue.len() < sent.len() && state.queue_next.is_some(),
            "the queue state was not paged: sent {} waiting {} next {:?}",
            sent.len(),
            state.queue.len(),
            state.queue_next
        );

        let watched = match client.watch_thread(thread).await? {
            Some(Change::ThreadSnapshot { state, .. }) => state.state,
            other => bail!("thread watch returned {other:?}"),
        };
        ensure!(
            watched.queue_next.is_none(),
            "the watched state still had a queue cursor"
        );
        let mut queued: Vec<_> = watched.queue.iter().map(|input| input.run).collect();
        queued.sort_unstable();
        ensure!(
            queued.iter().all(|run| sent.binary_search(run).is_ok()),
            "the watched state invented a queued input"
        );
        ensure!(
            serde_json::to_vec(&watched.queue)?.len() > 256 * limits::KIB,
            "the test did not exceed the old queue budget"
        );

        let mut reachable: Vec<_> = state.queue.iter().map(|input| input.run).collect();
        let mut after = state.queue_next;
        while let Some(cursor) = after {
            let page = client
                .request(&ListQueue {
                    thread,
                    after: Some(cursor),
                    limit: Some(200),
                })
                .await?;
            ensure!(!page.inputs.is_empty(), "a queue page was empty");
            reachable.extend(page.inputs.iter().map(|input| input.run));
            after = page.next;
        }
        reachable.sort_unstable();
        reachable.dedup();
        ensure!(
            reachable.len() > state.queue.len(),
            "the state cursor exposed no queued input beyond the first page"
        );
        ensure!(
            reachable == queued,
            "the watched snapshot and the paged state disagree"
        );

        let mut hydrated = client.request(&ReadThreadState { thread }).await?.state;
        client.hydrate_thread_state(thread, &mut hydrated).await?;
        ensure!(
            hydrated.queue.len() == queued.len() && hydrated.queue_next.is_none(),
            "the shared driver did not finish the queue pages"
        );

        let last = *queued.last().expect("queued inputs");
        let removed = client
            .request(&RemoveQueuedInput { thread, run: last })
            .await?;
        ensure!(
            removed.run == last && removed.prompt.text.starts_with("hold "),
            "removing a queued input returned the wrong original prompt"
        );

        client
            .request(&StopThread {
                thread,
                scope: StopScope::All,
                request_id: None,
            })
            .await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("queued input test timed out")?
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
        queue_past_budget(&writer, thread, daemon.root.path()).await?;
        let mut paged = writer.request(&ReadThreadState { thread }).await?.state;
        for _ in 0..300 {
            if paged.queue_next.is_some() {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
            paged = writer.request(&ReadThreadState { thread }).await?.state;
        }
        ensure!(
            paged.queue_next.is_some(),
            "the queue did not have a continuation page for the deletion race: {} queued",
            paged.queue.len()
        );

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
                    _ => None,
                },
                _ => None,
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

/// Importing a harness's saved session records each replayed turn as a
/// finished run, through the same settlement as a live one, and the thread
/// then prompts the same session.
#[tokio::test]
async fn importing_a_saved_session_records_its_turns() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let listed = client
            .request(&ListHarnessSessions {
                harness: "echo".to_owned(),
                project: None,
                cursor: None,
            })
            .await?;
        ensure!(
            listed.supported
                && listed
                    .sessions
                    .iter()
                    .any(|saved| saved.id == "saved-session"),
            "the saved session was not listed: {listed:?}"
        );
        let import = ImportSession {
            harness: "echo".to_owned(),
            session: "saved-session".to_owned(),
            project: None,
            title: None,
        };
        let thread = client.request(&import).await?.thread;
        ensure!(
            client.request(&import).await?.thread == thread,
            "importing the session twice made a second thread"
        );

        let page = client
            .request(&ListEntries {
                thread,
                anchor: EntryAnchor::Latest,
                limit: Some(50),
            })
            .await?;
        let answers: Vec<_> = page
            .entries
            .iter()
            .filter_map(|entry| match &entry.data {
                EntryData::Run(end) => end.answer.as_deref(),
                _ => None,
            })
            .collect();
        ensure!(
            answers == ["first answer", "second answer"],
            "the imported turns ended as {answers:?}"
        );
        let answer = complete(&client, thread, "after import").await?;
        ensure!(
            answer == "echo: after import",
            "the imported thread answered {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("import test timed out")?
}

/// Probing a model returns the harness as the server lists it afterwards, with
/// the model's thinking levels, so a client can replace its copy outright.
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
                .flat_map(|option| &option.choices)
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
        let listed = client.request(&ListHarnesses {}).await?.harnesses;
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
                option.id == id && option.value == OptionValue::Select(value.to_owned())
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

async fn patch_directories(
    writer: &TestClient,
    path: &str,
    edit: DirectoryEdit,
) -> Result<Vec<String>> {
    let updated = writer
        .request(&UpdateProject {
            project: path.to_owned(),
            name: None,
            changes: Some(ProjectSettingsPatch {
                additional_directories: Some(edit),
                ..ProjectSettingsPatch::default()
            }),
        })
        .await?
        .project;
    Ok(updated.settings.additional_directories)
}

/// A project whose name overflows its directory projection must still accept
/// a one-directory removal without silently dropping the other directories.
#[tokio::test]
async fn a_projected_project_keeps_directories_through_a_patch() -> Result<()> {
    let daemon = Daemon::new()?;
    let dir = daemon.root.path().join("large-project");
    fs::create_dir(&dir)?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let name = "p".repeat(70_000);
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let created = writer
            .request(&CreateProject {
                path: dir.to_str().context("UTF-8 path")?.to_owned(),
                name: Some(name.clone()),
            })
            .await?;
        ensure!(
            created.project.name == name,
            "the create result lost the project name"
        );
        let path = created.project.path;
        let directories: Vec<String> = (0..10)
            .map(|index| {
                let directory = daemon.root.path().join(format!("additional-{index}"));
                fs::create_dir(&directory)?;
                Ok(directory.to_str().context("UTF-8 directory")?.to_owned())
            })
            .collect::<Result<_>>()?;
        patch_directories(&writer, &path, DirectoryEdit::Replace(directories.clone())).await?;

        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let snapshot = viewer.watch_workspace().await?;
        let project = snapshot
            .state
            .projects
            .iter()
            .find(|project| project.path == path)
            .context("the large project was missing from the baseline")?;
        ensure!(project.partial, "the baseline did not mark a projection");
        ensure!(
            project.name.len() < name.len(),
            "the baseline carried the full project name"
        );
        ensure!(
            project.settings.additional_directories.len() == 8,
            "the baseline did not project the directory list: {:?}",
            project.settings.additional_directories
        );

        let removed = directories[0].clone();
        let kept =
            patch_directories(&writer, &path, DirectoryEdit::Remove(removed.clone())).await?;
        ensure!(
            kept.len() == 9 && !kept.contains(&removed),
            "removing one directory from a projection dropped others: {kept:?}"
        );
        ensure!(
            directories[1..]
                .iter()
                .all(|directory| kept.contains(directory)),
            "a directory unrelated to the removal was lost: {kept:?}"
        );

        let vanished = directories[1].clone();
        fs::remove_dir(&vanished)?;
        let kept =
            patch_directories(&writer, &path, DirectoryEdit::Remove(vanished.clone())).await?;
        ensure!(
            kept.len() == 8 && !kept.contains(&vanished),
            "a removed directory could not be forgotten after it disappeared"
        );

        let readded =
            patch_directories(&writer, &path, DirectoryEdit::Add(removed.clone())).await?;
        ensure!(
            readded.len() == 9 && readded.contains(&removed),
            "adding one directory replaced the stored list"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("large project test timed out")?
}

/// A model chosen for a launch, by role or by option id, wins over the
/// project's default model, which still applies when none is chosen.
#[tokio::test]
async fn a_chosen_model_overrides_the_project_default() -> Result<()> {
    let daemon = Daemon::new()?;
    let dir = daemon.root.path().join("project");
    fs::create_dir(&dir)?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let project = client
            .request(&CreateProject {
                path: dir.to_str().context("UTF-8 path")?.to_owned(),
                name: None,
            })
            .await?
            .project
            .path;
        client
            .request(&UpdateProject {
                project: project.clone(),
                name: None,
                changes: Some(ProjectSettingsPatch {
                    default_model: Patch::Set("deep".to_owned()),
                    ..ProjectSettingsPatch::default()
                }),
            })
            .await?;
        let echo = client
            .request(&HarnessOptions {
                harness: "echo".to_owned(),
                model: "echo".to_owned(),
            })
            .await?
            .harness;
        let mut settings = LaunchSettings {
            project: Some(project.clone()),
            harness: Some(echo.id.clone()),
            ..LaunchSettings::default()
        };
        settings.set(
            &echo.options,
            "model",
            OptionValue::Select("echo".to_owned()),
        );
        ensure!(
            settings.model.as_deref() == Some("echo"),
            "a model chosen from the catalog did not launch by role: {settings:?}"
        );
        let unchosen = LaunchSettings {
            project: Some(project.clone()),
            harness: Some(echo.id.clone()),
            ..LaunchSettings::default()
        };
        let by_id = LaunchSettings {
            project: Some(project),
            harness: Some(echo.id.clone()),
            options: [("model".to_owned(), OptionValue::Select("echo".to_owned()))].into(),
            ..LaunchSettings::default()
        };
        for (settings, expected) in [(settings, "echo"), (by_id, "echo"), (unchosen, "deep")] {
            let submission = Submission::Launch {
                launch: Box::new(settings.launch(Some(Prompt::new("hi")))),
                register: false,
            };
            let SubmissionOutcome::Created(launched) = submission
                .submit(&client.requests(), IdempotencyKey::generate(), &[])
                .await
            else {
                bail!("the launch did not create a thread");
            };
            client
                .request(&WaitThread {
                    thread: launched.thread,
                    run: launched.run,
                    timeout_ms: Some(10_000),
                })
                .await?;
            let state = client
                .request(&ReadThreadState {
                    thread: launched.thread,
                })
                .await?
                .state;
            let model = state
                .options
                .iter()
                .find(|option| option.role() == OptionRole::Model)
                .map(|option| &option.value);
            ensure!(
                model == Some(&OptionValue::Select(expected.to_owned())),
                "{settings:?} launched with {model:?}, not {expected}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("chosen model test timed out")?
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
    use viz_client::protocol::WorkspaceChange;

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
        ensure!(project.branch.as_deref() == Some("main"));
        driver.watch_workspace().await?;
        git(&repo, &["switch", "-c", "observed"])?;
        loop {
            let incoming = driver.recv().await.context("closed directory watch")?;
            if let Change::Workspace { changes, .. } = incoming && changes.iter().any(|change| {
                matches!(change,
                    WorkspaceChange::ProjectUpsert { project: updated }
                        if updated.id == project.id && updated.branch.as_deref() == Some("observed")
                )
            }) {
                return Ok(());
            }
        }
    })
    .await;
    stop(&mut server).await?;
    result.context("git switch did not reach the directory watch")?
}

/// A launch that leaves the checkout to inherit follows the project's default,
/// and an explicit `Local` overrides a new-worktree default.
#[tokio::test]
async fn an_explicit_local_checkout_overrides_a_new_worktree_default() -> Result<()> {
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
        client
            .request(&UpdateProject {
                project: project.clone(),
                name: None,
                changes: Some(ProjectSettingsPatch {
                    default_checkout: Some(DefaultCheckout::NewWorktree),
                    ..ProjectSettingsPatch::default()
                }),
            })
            .await?;
        let launch = |worktree| LaunchThread {
            placement: Placement {
                project: Some(project.clone()),
                worktree,
                ..Placement::default()
            },
            ..LaunchThread::default()
        };
        let local = client
            .request(&launch(Some(WorktreeTarget::Local)))
            .await?
            .thread;
        let state = client
            .request(&ReadThreadState { thread: local })
            .await?
            .state;
        ensure!(
            state.cwd == project && state.worktree.is_none(),
            "an explicit Local launch ran in {} ({:?})",
            state.cwd,
            state.worktree
        );
        let inherited = client.request(&launch(None)).await?.thread;
        let state = client
            .request(&ReadThreadState { thread: inherited })
            .await?
            .state;
        ensure!(
            state.cwd != project && state.worktree.is_some(),
            "an inheriting launch did not get a new worktree: {}",
            state.cwd
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("checkout default test timed out")?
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

        fs::remove_file(daemon.root.path().join("stall"))?;
        fs::write(daemon.root.path().join("fixed"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 3).await?;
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

/// An interrupt's queue hold survives a restart, and releasing it runs each
/// queued input without waiting for another message.
#[tokio::test]
async fn held_queue_survives_restart_and_can_be_released() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let interrupted = send(&client, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let first = send(&client, thread, "first").await?;
        let second = send(&client, thread, "second").await?;
        client
            .request(&StopThread {
                thread,
                scope: StopScope::Turn,
                request_id: None,
            })
            .await?;
        fs::write(&release, "")?;
        let outcome = client
            .request(&WaitThread {
                thread,
                run: Some(interrupted),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(!outcome.timed_out, "the interrupted turn did not end");
        let state =
            wait_for_state(&client, thread, Duration::from_secs(10), |state| state.held).await?;
        ensure!(
            state
                .queue
                .iter()
                .map(|input| input.run)
                .collect::<Vec<_>>()
                == [first, second],
            "the held queue changed before the restart: {:?}",
            state.queue
        );

        stop(&mut server).await?;
        drop(client);
        server = daemon.spawn()?;
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.held,
            "the restart lost the queue hold: {:?}",
            state.held
        );
        ensure!(
            state
                .queue
                .iter()
                .map(|input| input.run)
                .collect::<Vec<_>>()
                == [first, second],
            "the restart lost the held inputs: {:?}",
            state.queue
        );

        client.request(&ReleaseQueue { thread }).await?;
        let first_answer = wait_answer(&client, thread, first).await?;
        ensure!(
            first_answer.ends_with("first"),
            "the first released input did not run: {first_answer:?}"
        );
        let second_answer = wait_answer(&client, thread, second).await?;
        ensure!(
            second_answer.ends_with("second"),
            "the second released input did not run: {second_answer:?}"
        );
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            !state.held && state.queue.is_empty(),
            "the queue stayed held after release: {:?}",
            state.held
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("queue hold restart test timed out")?
}

/// Interrupting a turn holds the queue; the next input runs merged with it.
#[tokio::test]
async fn interrupt_holds_the_queue_for_the_next_input() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let held = send(&client, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let first = send(&client, thread, "first").await?;
        let second = send(&client, thread, "second").await?;
        client
            .request(&StopThread {
                thread,
                scope: StopScope::Turn,
                request_id: None,
            })
            .await?;
        fs::write(&release, "")?;
        let outcome = client
            .request(&WaitThread {
                thread,
                run: Some(held),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(!outcome.timed_out, "the interrupted turn did not end");

        let state = client.request(&ReadThreadState { thread }).await?.state;
        let waiting: Vec<_> = state.queue.iter().map(|input| input.run).collect();
        ensure!(
            state.held && waiting == [first, second],
            "the interrupt did not hold the queue: held {:?}, {waiting:?}",
            state.held
        );

        let merged = send(&client, thread, "third").await?;
        let answer = wait_answer(&client, thread, merged).await?;
        ensure!(
            answer == "echo: first\n\nsecond\n\nthird",
            "the held inputs did not run with the next one: {answer:?}"
        );
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            !state.held && state.queue.is_empty(),
            "the queue stayed held"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("interrupt test timed out")?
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
                request_id: Some(IdempotencyKey::generate()),
            })
            .await?;
        ensure!(
            stopped.run == Some(run) && stopped.state == Some(RunState::Running),
            "the stop did not commit against the running attempt: {stopped:?}"
        );

        let outcome = client
            .request(&WaitThread {
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(!outcome.timed_out, "the stopped attempt never ended");
        let state = outcome.run.context("no run in the wait result")?.state;
        ensure!(
            state == RunState::Cancelled,
            "the late response reclassified the run as {state:?}"
        );

        let cancels = fs::read_to_string(daemon.root.path().join("slow.cancels"))?;
        ensure!(
            !cancels.is_empty(),
            "the winning stop did not reach the harness: {cancels:?}"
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
                _ => None,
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
                request_id: Some(IdempotencyKey::generate()),
            })
            .await?;
        ensure!(
            later.state == Some(RunState::Cancelled),
            "a later stop changed the settled outcome: {later:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("late-response stop test timed out")?
}

async fn send(
    client: &TestClient,
    thread: ThreadId,
    prompt: &str,
) -> Result<viz_client::protocol::RunId> {
    Ok(client
        .request(&SendInput {
            thread,
            prompt: Some(Prompt::new(prompt)),
            request_id: None,
        })
        .await?
        .run)
}

async fn queued(client: &TestClient, thread: ThreadId) -> Result<Vec<viz_client::protocol::RunId>> {
    Ok(client
        .request(&ReadThreadState { thread })
        .await?
        .state
        .queue
        .into_iter()
        .map(|input| input.run)
        .collect())
}

async fn wait_answer(
    client: &TestClient,
    thread: ThreadId,
    run: viz_client::protocol::RunId,
) -> Result<String> {
    let outcome = client
        .request(&WaitThread {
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

fn started(releases: &[PathBuf]) -> Vec<usize> {
    releases
        .iter()
        .enumerate()
        .filter(|(_, release)| release.with_extension("started").exists())
        .map(|(index, _)| index)
        .collect()
}

/// Waits until every `wanted` run has started, failing if one outside
/// `allowed` starts first. The fixture leaves `.started` files behind, so
/// earlier runs stay in the observed set.
async fn wait_started(releases: &[PathBuf], allowed: &[usize], wanted: &[usize]) -> Result<()> {
    let deadline = time::Instant::now() + Duration::from_secs(15);
    loop {
        let running = started(releases);
        ensure!(
            running.iter().all(|index| allowed.contains(index)),
            "a run outside the permitted set started: {running:?} (permitted {allowed:?})"
        );
        if wanted.iter().all(|index| running.contains(index)) {
            return Ok(());
        }
        ensure!(
            time::Instant::now() < deadline,
            "timed out waiting for runs {wanted:?}; started {running:?}"
        );
        time::sleep(Duration::from_millis(20)).await;
    }
}

async fn launch_holds(client: &TestClient, releases: &[PathBuf]) -> Result<Vec<(ThreadId, RunId)>> {
    let mut runs = Vec::with_capacity(releases.len());
    for release in releases {
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let sent = client
            .request(&SendInput {
                thread,
                prompt: Some(Prompt::new(format!("hold {}", release.display()))),
                request_id: None,
            })
            .await?;
        // Wait for this launch to resolve admission before starting the next,
        // so launch order is not a worker-scheduling race.
        await_admission(client, thread, release).await?;
        runs.push((thread, sent.run));
    }
    Ok(runs)
}

/// Waits until `thread` either starts its held input or records a capacity
/// wait, so the caller observes admission's decision before queueing more.
async fn await_admission(client: &TestClient, thread: ThreadId, release: &Path) -> Result<()> {
    time::timeout(Duration::from_secs(10), async {
        loop {
            if release.with_extension("started").exists() {
                return Ok(());
            }
            if capacity(client, thread).await?.is_some() {
                return Ok(());
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for a launch to resolve admission")?
}

async fn capacity(client: &TestClient, thread: ThreadId) -> Result<Option<CapacityWait>> {
    Ok(client
        .request(&ReadThreadState { thread })
        .await?
        .state
        .capacity)
}

async fn interrupted(client: &TestClient, thread: ThreadId, run: RunId) -> Result<bool> {
    let outcome = client
        .request(&WaitThread {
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

/// A crash leaves running rows behind. Restart settles them as interrupted
/// before workers can admit queued work, and the queued remainder still
/// observes the group limit.
#[tokio::test]
async fn quota_capacity_survives_restart() -> Result<()> {
    let daemon = Daemon::configured(
        "quota-restart",
        "[server.quota_groups.limit]\nactive = 2\n",
        "quota_group = \"limit\"\n",
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let releases = hold_releases(daemon.root.path(), "restart", 5);
        let runs = launch_holds(&client, &releases).await?;
        wait_started(&releases, &[0, 1], &[0, 1]).await?;
        ensure!(
            started(&releases) == [0, 1],
            "the group admitted more than two runs before the restart: {:?}",
            started(&releases)
        );
        for (index, (thread, _)) in runs.iter().enumerate().skip(2) {
            let wait = capacity(&client, *thread).await?;
            ensure!(
                wait.as_ref().is_some_and(|wait| wait.group == "limit"),
                "queued run {index} did not report capacity wait: {wait:?}"
            );
            ensure!(
                queued(&client, *thread).await? == [runs[index].1],
                "the capacity wait hid the pending input"
            );
        }

        // Kill mid-turn, without a shutdown settlement, and release the two
        // orphaned fixture processes so none outlives this test.
        server.kill().await?;
        server.wait().await?;
        fs::write(&releases[0], "")?;
        fs::write(&releases[1], "")?;

        let mut restarted = daemon.spawn()?;
        let endpoint = daemon.endpoint();
        let client = connect(&mut restarted, &endpoint).await?;

        // The two interrupted attempts must not be re-run, and their slots
        // must not let the three queued runs exceed the limit.
        for (thread, run) in runs.iter().take(2) {
            ensure!(
                interrupted(&client, *thread, *run).await?,
                "a run left running by the crash was not interrupted"
            );
        }
        wait_started(&releases, &[0, 1, 2, 3], &[2, 3]).await?;
        ensure!(
            started(&releases) == [0, 1, 2, 3],
            "the restarted group admitted too many runs: {:?}",
            started(&releases)
        );
        let wait = capacity(&client, runs[4].0).await?;
        ensure!(
            wait.as_ref().is_some_and(|wait| wait.group == "limit"),
            "the last queued run lost its capacity wait after the restart: {wait:?}"
        );

        fs::write(&releases[2], "")?;
        wait_started(&releases, &[0, 1, 2, 3, 4], &[4]).await?;
        fs::write(&releases[3], "")?;
        fs::write(&releases[4], "")?;
        for (thread, run) in runs.iter().skip(2) {
            wait_answer(&client, *thread, *run).await?;
        }
        stop(&mut restarted).await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("quota restart test timed out")??;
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
            answer.contains("User: durable")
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
    let mut config = fs::read_to_string(&daemon.config)?;
    let _ = write!(
        config,
        "[client.server]\nsocket = {}\n",
        toml_string(&daemon.socket)?
    );
    fs::write(&daemon.config, config)?;
    let output = Command::new(env!("CARGO_BIN_EXE_viz"))
        .arg("--config")
        .arg(&daemon.config)
        .args(["thread", "list"])
        .env_clear()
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
            thread,
            run: Some(sent.run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(!outcome.timed_out, "echo ACP run did not finish");
    let run = outcome
        .run
        .context("server did not return the submitted run")?;
    match run.state {
        RunState::Completed {
            answer: Some(answer),
        } => {
            ensure!(answer == "echo: smoke", "unexpected ACP answer: {answer:?}");
        }
        other => bail!("echo ACP run did not complete with an answer: {other:?}"),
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

#[tokio::test]
async fn workspace_bootstrap_lists_large_drafts_and_rejects_an_old_epoch() -> Result<()> {
    use viz_client::protocol::{
        Draft, DraftId, DraftTarget, ReadDraft, SaveDraft, StreamId, WatchPage, WatchWorkspace,
    };

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut driver = connect(&mut server, &endpoint).await?;
        let mut ids = Vec::new();
        for index in 0..3 {
            let id = DraftId::new();
            ids.push(id);
            driver
                .request(&SaveDraft {
                    draft: Draft {
                        id,
                        target: DraftTarget::Launch(Box::default()),
                        prompt: Prompt::new("D".repeat(800_000)),
                        updated_at: index,
                    },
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
        for draft in ids {
            let loaded = driver
                .request(&ReadDraft { draft })
                .await?
                .context("draft missing")?;
            ensure!(loaded.prompt.text.len() == 800_000);
        }
        let watch = WatchWorkspace {
            stream: StreamId(42),
            since: None,
            next: false,
        };
        let WatchPage::Baseline { cursor, .. } = driver.request(&watch).await? else {
            bail!("missing raw directory baseline");
        };
        drop(driver);
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let driver = connect(&mut server, &endpoint).await?;
        ensure!(matches!(
            driver
                .request(&WatchWorkspace {
                    since: Some(cursor),
                    ..watch
                })
                .await?,
            WatchPage::Reset
        ));
        let WatchPage::Baseline {
            cursor: restarted, ..
        } = driver.request(&watch).await?
        else {
            bail!("missing restarted directory baseline");
        };
        ensure!(restarted.epoch != cursor.epoch && restarted.seq >= cursor.seq);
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
            !reconnected.state.resumed,
            "reconnecting used a replay instead of a full snapshot"
        );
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

#[tokio::test]
async fn an_idle_thread_watch_survives_journal_retention() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(120), async {
        let endpoint = daemon.endpoint();
        let mut driver = connect(&mut server, &endpoint).await?;
        driver.watch_workspace().await?;
        let watched = driver.request(&LaunchThread::default()).await?;
        ensure!(
            matches!(
                driver.watch_thread(watched.thread).await?,
                Some(Change::ThreadSnapshot { .. })
            ),
            "thread watch did not return a baseline"
        );
        let live = driver.live_client()?;
        let other = driver.request(&LaunchThread::default()).await?;
        // Each update journals a thread and a directory row. Staying above
        // the 8192-row retention window prunes the watched thread's baseline.
        // The session drains its own connection, so these updates advance the
        // idle watch instead of overflowing its notification inbox.
        for batch in 0..50_u32 {
            for index in 0..100_u32 {
                live.request(&UpdateThread {
                    thread: other.thread,
                    title: Patch::Set(format!("other {batch} {index}")),
                    project: Patch::Keep,
                })
                .await?;
            }
        }
        drop(driver);
        let mut reconnected = TestClient::connect(&daemon.endpoint(), None).await?;
        let Some(Change::ThreadSnapshot { state, .. }) =
            reconnected.watch_thread(watched.thread).await?
        else {
            bail!("missing reconnected thread state");
        };
        ensure!(
            !state.resumed,
            "an idle watch replayed instead of taking a fresh baseline after retention"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("idle watch retention test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn deleting_a_watched_thread_releases_its_subscription_slot() -> Result<()> {
    use viz_client::protocol::{Notification, StreamId, ThreadChange, Watch, WatchPage};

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
            let stream = StreamId(u64::from(cycle) + 1);
            let baseline = connection
                .client
                .request(&Watch {
                    thread,
                    stream,
                    since: None,
                })
                .await?;
            ensure!(
                matches!(baseline, WatchPage::Baseline { .. }),
                "watch {} did not return a baseline",
                cycle + 1
            );
            connection
                .client
                .request(&DeleteThread {
                    thread,
                    remove_worktree: false,
                })
                .await?;
            loop {
                match connection.notifications.recv().await {
                    Some(Notification::ThreadDelta(delta)) if delta.stream == stream => {
                        // A state refresh, live delta, or watermark may arrive
                        // before the deletion is journaled; only the reset
                        // releases the subscription slot.
                        if matches!(delta.change, ThreadChange::Reset) {
                            break;
                        }
                    }
                    Some(_) => {}
                    None => bail!("socket closed before the deletion reset"),
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("watch deletion slot test timed out")??;
    stop(&mut server).await
}

/// One editor of a draft, as a client drives [`DraftSync`].
struct Editor {
    driver: TestClient,
    directory: viz_client::workspace::WorkspaceReplica,
    sync: viz_client::draft::DraftSync,
    prompt: Prompt,
}

impl Editor {
    async fn open(mut driver: TestClient, id: viz_client::protocol::DraftId) -> Result<Self> {
        let snapshot = driver.watch_workspace().await?;
        let mut editor = Self {
            driver,
            directory: viz_client::workspace::WorkspaceReplica::from_snapshot(
                snapshot.seq,
                snapshot.state,
            ),
            sync: viz_client::draft::DraftSync::default(),
            prompt: Prompt::default(),
        };
        let action = editor.sync.open(id, &editor.directory, &editor.prompt);
        editor.act(action).await?;
        Ok(editor)
    }

    async fn act(&mut self, mut action: Option<viz_client::draft::DraftAction>) -> Result<()> {
        use viz_client::{
            draft::DraftAction,
            protocol::{DeleteDraft, ReadDraft, SaveDraft},
        };
        while let Some(next) = action.take() {
            action = match next {
                DraftAction::Show(prompt) => {
                    self.prompt = prompt;
                    None
                }
                DraftAction::Read(draft) => {
                    let body = self.driver.request(&ReadDraft { draft }).await?;
                    self.sync.loaded(draft, body, &self.prompt)
                }
                DraftAction::Write(write) => {
                    let revision = if let Some(draft) = write.draft {
                        self.driver.request(&SaveDraft { draft }).await?.revision
                    } else {
                        self.driver
                            .request(&DeleteDraft { draft: write.id })
                            .await?;
                        0
                    };
                    self.sync
                        .saved(write.id, write.ticket, revision, &self.prompt)
                }
            };
        }
        Ok(())
    }

    async fn type_and_save(&mut self, text: &str) -> Result<()> {
        self.prompt = Prompt::new(text);
        let target = viz_client::protocol::DraftTarget::Launch(Box::default());
        let action = self.sync.save(&self.prompt, target, unix_ms());
        self.act(action).await
    }

    /// Follows the directory until the editor shows `text`.
    async fn shows(&mut self, text: &str) -> Result<()> {
        while self.prompt.text != text {
            match self.driver.recv().await.context("socket closed")? {
                Change::Workspace { seq, changes } => {
                    self.directory.apply_batch(seq, changes);
                }
                _ => continue,
            }
            let action = self.sync.directory(&self.directory, &self.prompt);
            self.act(action).await?;
        }
        Ok(())
    }
}

/// Two editors of one draft see each other's saves; an editor holding
/// unsaved text keeps it; a reopened editor loads the last save.
#[tokio::test]
async fn two_editors_follow_one_draft() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let id = viz_client::protocol::DraftId::new();
        let mut tui = Editor::open(connect(&mut server, &endpoint).await?, id).await?;
        let mut desktop = Editor::open(connect(&mut server, &endpoint).await?, id).await?;

        tui.type_and_save("plan the release").await?;
        desktop.shows("plan the release").await?;

        desktop
            .type_and_save("plan the release, then tag it")
            .await?;
        tui.shows("plan the release, then tag it").await?;

        // Unsaved text outlives a newer save from elsewhere, then wins.
        tui.prompt = Prompt::new("typed, not yet saved");
        desktop.type_and_save("saved elsewhere meanwhile").await?;
        let revision = loop {
            let incoming = tui.driver.recv().await.context("socket closed")?;
            if let Change::Workspace { seq, changes } = incoming {
                tui.directory.apply_batch(seq, changes);
                let action = tui.sync.directory(&tui.directory, &tui.prompt);
                tui.act(action).await?;
                if let Some(summary) = tui.directory.draft_summary(id) {
                    break summary.revision;
                }
            }
        };
        ensure!(revision == 3 && tui.prompt.text == "typed, not yet saved");
        tui.type_and_save("typed, now saved").await?;
        desktop.shows("typed, now saved").await?;

        let reopened = Editor::open(connect(&mut server, &endpoint).await?, id).await?;
        ensure!(reopened.prompt.text == "typed, now saved");
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("shared draft test timed out")??;
    stop(&mut server).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notification_overflow_reconnects_to_the_latest_workspace_state() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftTarget, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(40), async {
        let endpoint = daemon.endpoint();
        let writer = connect(&mut server, &endpoint).await?;
        let (mut session, gate) = SlowSession::start(&endpoint, None);
        session.wait_connected().await?;

        let id = DraftId::new();
        let mut latest = 0;
        for updated_at in 1..=1100 {
            if writer
                .request(&SaveDraft {
                    draft: Draft {
                        id,
                        target: DraftTarget::Launch(Box::default()),
                        prompt: Prompt::new(format!("draft {updated_at}")),
                        updated_at,
                    },
                })
                .await
                .is_err()
            {
                break;
            }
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

#[tokio::test]
async fn workspace_pages_share_a_revision_and_replay_concurrent_changes() -> Result<()> {
    use viz_client::protocol::{StreamId, WatchPage, WatchWorkspace, WorkspaceChange};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(20), async {
        let driver = connect(&mut server, &daemon.endpoint()).await?;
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
        let watch = WatchWorkspace { stream: StreamId(11), since: None, next: false };
        let WatchPage::Baseline { cursor, mut state, mut more } = driver.request(&watch).await? else {
            bail!("missing first bootstrap page");
        };
        ensure!(more, "fixture should span directory pages");
        let changed = projects.last().context("missing last project")?.clone();
        driver.request(&UpdateProject { project: changed.clone(), name: Some("renamed".into()), changes: None }).await?;
        while more {
            let WatchPage::Baseline { cursor: next_cursor, state: next, more: continues } =
                driver.request(&WatchWorkspace { next: true, ..watch }).await?
            else {
                bail!("missing subsequent bootstrap page");
            };
            ensure!(cursor == next_cursor);
            state.extend(next);
            more = continues;
        }
        ensure!(state.len() == projects.len());
        ensure!(state.iter().any(|change| matches!(change,
            WorkspaceChange::ProjectUpsert { project } if project.path == changed && project.name.starts_with('3')
        )));
        let WatchPage::Replay { changes, cursor: next, more: false } = driver.request(&WatchWorkspace { since: Some(cursor), ..watch }).await? else {
            bail!("expected one replay page");
        };
        ensure!(next.seq > cursor.seq);
        ensure!(changes.iter().any(|change| matches!(change,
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

fn replayed_big_tool(changes: &[ThreadChange]) -> Option<&Entry> {
    for change in changes {
        if let ThreadChange::Upsert(entries) = change
            && let Some(entry) = big_tool_entry(entries)
        {
            return Some(entry);
        }
    }
    None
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

async fn replay_all(
    writer: &TestClient,
    watch: &Watch,
    mut since: Option<JournalCursor>,
) -> Result<Vec<ThreadChange>> {
    let mut changes = Vec::new();
    loop {
        let WatchPage::Replay {
            cursor,
            changes: page,
            more,
        } = writer.request(&Watch { since, ..*watch }).await?
        else {
            bail!("committed big tool reset the subscription");
        };
        changes.extend(page);
        since = Some(cursor);
        if !more {
            return Ok(changes);
        }
    }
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
        let (rev, bytes) = viz_client::content::entry_revisioned(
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
        let EntryData::Transcript(transcript) = serde_json::from_slice::<EntryData>(&bytes)? else {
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
async fn oversized_tool_is_bounded_live_replay_and_history() -> Result<()> {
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

        let watch = Watch {
            thread,
            stream: StreamId(92),
            since: None,
        };
        let WatchPage::Baseline { cursor, .. } = writer.request(&watch).await? else {
            bail!("missing raw baseline before commit");
        };
        fs::write(&release, "")?;
        let settled = writer
            .request(&WaitThread {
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

        let replayed = replay_all(&writer, &watch, Some(cursor)).await?;
        let replayed_tool =
            replayed_big_tool(&replayed).context("replay did not carry the big tool")?;
        assert_bounded_big_tool(replayed_tool)?;

        let fresh = all_entries(&writer, thread).await?;
        let entry = big_tool_entry(&fresh).context("fresh history did not carry the big tool")?;
        assert_bounded_big_tool(entry)?;

        let requests = writer.requests();
        let (rev, bytes) =
            viz_client::content::entry_revisioned(&requests, thread, entry.id, 16 * 1024 * 1024)
                .await?;
        ensure!(
            rev == entry.rev,
            "hydrated revision {rev} did not match {}",
            entry.rev
        );
        let EntryData::Transcript(transcript) = serde_json::from_slice::<EntryData>(&bytes)? else {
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
