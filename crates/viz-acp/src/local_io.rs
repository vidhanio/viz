//! Opt-in v1 terminal operations on the client's host.
//!
//! v1 harnesses run commands through the client; v2 harnesses own their
//! terminals and report them as session updates. [`Host`] serves the v1
//! terminal requests, bounds retained output, and reports each change as the
//! v2 terminal update the core folds.
//! [`run_terminal`] owns each terminal child, captures its pipes, and reports
//! its one exit event.

use std::{
    collections::{HashMap, hash_map::Entry},
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use agent_client_protocol::{Error, JsonRpcResponse as _, schema::MaybeUndefined};
use base64::Engine as _;
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::{Child, Command},
    sync::{mpsc, watch},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use crate::{
    process::{ExitWatcher, ProcessGroup, runtime_env},
    schema,
    v1::wire::{
        CreateTerminalRequest, CreateTerminalResponse, KillTerminalRequest, KillTerminalResponse,
        ReleaseTerminalRequest, ReleaseTerminalResponse, SessionId, TerminalExitStatus, TerminalId,
        TerminalOutputRequest, TerminalOutputResponse, WaitForTerminalExitResponse,
    },
};

const OUTPUT_LIMIT: usize = 1024 * 1024;
const OUTPUT_DEFAULT: u64 = 64 * 1024;
const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// Whether to execute agent-supplied commands on the client's host.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TerminalAccess {
    #[default]
    Disabled,
    /// Runs commands with the client's OS permissions and a scrubbed inherited
    /// environment.
    Local,
}

pub struct Host {
    access: TerminalAccess,
    cwd: PathBuf,
    root: Option<PathBuf>,
    exits: ExitWatcher,
    terminals: HashMap<TerminalId, Terminal>,
    /// Terminals whose output or exit changed since [`Self::changed`] last
    /// reported them, with the last snapshot of one that is gone.
    changed: HashMap<TerminalId, Option<Snapshot>>,
    events: mpsc::Sender<(TerminalId, Event)>,
    receiver: mpsc::Receiver<(TerminalId, Event)>,
    shutdown: CancellationToken,
    processes: TaskTracker,
}

struct Terminal {
    session: SessionId,
    output: Output,
    state: TerminalState,
}

enum TerminalState {
    Running {
        // A released terminal keeps receiving output through process exit.
        released: bool,
        status: watch::Sender<Option<TerminalExitStatus>>,
        cancel: CancellationToken,
    },
    Exited(Option<TerminalExitStatus>),
}

impl Terminal {
    fn visible_to(&self, session: &SessionId) -> bool {
        &self.session == session
            && !matches!(self.state, TerminalState::Running { released: true, .. })
    }

    fn cancel(&self) {
        if let TerminalState::Running { cancel, .. } = &self.state {
            cancel.cancel();
        }
    }
}

impl Host {
    pub(crate) async fn new(
        access: TerminalAccess,
        cwd: &Path,
        exits: ExitWatcher,
    ) -> crate::error::Result<Self> {
        let root = if access == TerminalAccess::Local {
            if !cwd.is_absolute() {
                return Err(crate::Error::Path(cwd.to_owned()));
            }
            let root = tokio::fs::canonicalize(cwd)
                .await
                .map_err(|source| crate::Error::Io {
                    operation: "resolving an ACP terminal root",
                    source,
                })?;
            if !root.is_dir() {
                return Err(crate::Error::Path(root));
            }
            Some(root)
        } else {
            None
        };
        let (events, receiver) = mpsc::channel(32);
        Ok(Self {
            access,
            cwd: cwd.to_owned(),
            root,
            exits,
            terminals: HashMap::new(),
            shutdown: CancellationToken::new(),
            processes: TaskTracker::new(),
            changed: HashMap::new(),
            events,
            receiver,
        })
    }

    pub async fn create_terminal(
        &mut self,
        request: CreateTerminalRequest,
        method: &str,
    ) -> Result<Value, Error> {
        self.flush();
        if self.access != TerminalAccess::Local {
            return Err(Error::method_not_found());
        }
        let id = self.create(request).await?;
        CreateTerminalResponse::new(id).into_json(method)
    }

    pub fn terminal_output(
        &mut self,
        request: &TerminalOutputRequest,
        method: &str,
    ) -> Result<Value, Error> {
        self.flush();
        self.output(&request.session_id, &request.terminal_id)
            .ok_or_else(unknown_terminal)?
            .into_json(method)
    }

    pub fn kill_terminal(
        &mut self,
        request: &KillTerminalRequest,
        method: &str,
    ) -> Result<Value, Error> {
        self.flush();
        self.terminal(&request.session_id, &request.terminal_id)?
            .cancel();
        KillTerminalResponse::new().into_json(method)
    }

    pub fn release_terminal(
        &mut self,
        request: &ReleaseTerminalRequest,
        method: &str,
    ) -> Result<Value, Error> {
        self.flush();
        let Entry::Occupied(mut entry) = self.terminals.entry(request.terminal_id.clone()) else {
            return Err(unknown_terminal());
        };
        if !entry.get().visible_to(&request.session_id) {
            return Err(unknown_terminal());
        }
        match &mut entry.get_mut().state {
            TerminalState::Running {
                released, cancel, ..
            } => {
                *released = true;
                cancel.cancel();
            }
            TerminalState::Exited(_) => {
                entry.remove();
            }
        }
        ReleaseTerminalResponse::new().into_json(method)
    }

    pub fn wait_for_exit(
        &self,
        session: &SessionId,
        id: &TerminalId,
    ) -> impl Future<Output = Result<WaitForTerminalExitResponse, Error>> + use<> {
        let terminal = self
            .terminal(session, id)
            .map(|terminal| match &terminal.state {
                TerminalState::Running { status, .. } => (Some(status.subscribe()), None),
                TerminalState::Exited(exit) => (None, exit.clone()),
            });
        async move {
            let (status, exit) = terminal?;
            let exit = if let Some(mut status) = status {
                status
                    .wait_for(Option::is_some)
                    .await
                    .map_err(Error::into_internal_error)?
                    .clone()
            } else {
                exit
            };
            Ok(WaitForTerminalExitResponse::new(exit.ok_or_else(|| {
                Error::internal_error().data("terminal wait failed")
            })?))
        }
    }

    async fn create(&mut self, request: CreateTerminalRequest) -> Result<TerminalId, Error> {
        let requested = match request.cwd.as_deref() {
            Some(path) if path.is_absolute() => std::borrow::Cow::Borrowed(path),
            Some(path) => std::borrow::Cow::Owned(self.cwd.join(path)),
            None => std::borrow::Cow::Borrowed(self.cwd.as_path()),
        };
        let cwd = tokio::fs::canonicalize(requested.as_ref())
            .await
            .map_err(Error::into_internal_error)?;
        if !self.root.as_ref().is_some_and(|root| cwd.starts_with(root)) {
            return Err(
                Error::invalid_params().data("path must be inside the client workspace root")
            );
        }
        let child = Command::new(&request.command)
            .args(request.args)
            .current_dir(cwd)
            .env_clear()
            .envs(runtime_env())
            .envs(
                request
                    .env
                    .into_iter()
                    .map(|entry| (entry.name, entry.value)),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(Error::into_internal_error)?;
        let group = ProcessGroup::new(&child, self.exits.clone());
        let limit = request.output_byte_limit.unwrap_or(OUTPUT_DEFAULT);
        let limit = usize::try_from(limit)
            .unwrap_or(OUTPUT_LIMIT)
            .min(OUTPUT_LIMIT);
        let cancel = self.shutdown.child_token();
        let id = TerminalId::new(Uuid::new_v4().simple().to_string());
        let terminal = Terminal {
            session: request.session_id,
            output: Output::new(limit),
            state: TerminalState::Running {
                released: false,
                status: watch::channel(None).0,
                cancel: cancel.clone(),
            },
        };
        self.terminals.insert(id.clone(), terminal);
        self.changed.insert(id.clone(), None);
        self.processes.spawn(run_terminal(
            child,
            group,
            self.events.clone(),
            id.clone(),
            cancel,
        ));
        Ok(id)
    }

    fn terminal(&self, session: &SessionId, id: &TerminalId) -> Result<&Terminal, Error> {
        self.terminals
            .get(id)
            .filter(|terminal| terminal.visible_to(session))
            .ok_or_else(unknown_terminal)
    }

    fn output(&self, session: &SessionId, id: &TerminalId) -> Option<TerminalOutputResponse> {
        let terminal = self.terminal(session, id).ok()?;
        let exit = match &terminal.state {
            TerminalState::Running { .. } => None,
            TerminalState::Exited(exit) => exit.clone(),
        };
        Some(terminal.output.snapshot(exit))
    }

    /// Applies the next terminal event. The host keeps a sender, so the
    /// stream ends only once [`Self::close_events`] closed it, after which
    /// this never completes.
    pub async fn update(&mut self) {
        match self.receiver.recv().await {
            Some((id, event)) => self.apply(&id, event),
            None => std::future::pending().await,
        }
    }

    /// Makes already-delivered pipe events visible to a terminal query or
    /// transcript batch. Bound the work even while the terminal keeps writing.
    pub fn flush(&mut self) {
        for _ in 0..self.receiver.len() {
            let Ok((id, event)) = self.receiver.try_recv() else {
                break;
            };
            self.apply(&id, event);
        }
    }

    pub fn close_events(&mut self) {
        self.receiver.close();
    }

    fn apply(&mut self, id: &TerminalId, event: Event) {
        let terminal = self
            .terminals
            .get_mut(id)
            .expect("terminal retained through exit");
        self.changed.entry(id.clone()).or_insert(None);
        match event {
            Event::Output(bytes) => terminal.output.push(&bytes),
            Event::Exit(exit) => {
                let TerminalState::Running {
                    released, status, ..
                } = &terminal.state
                else {
                    // A repeated exit is idempotent: the terminal is already
                    // settled.
                    return;
                };
                let released = *released;
                let status = status.clone();
                terminal.state = TerminalState::Exited(exit.clone());
                if let Some(exit) = &exit {
                    status.send_replace(Some(exit.clone()));
                }
                if released && let Some(terminal) = self.terminals.remove(id) {
                    let output = terminal.output.snapshot(exit);
                    let snapshot = Snapshot {
                        session: terminal.session,
                        output,
                    };
                    self.changed.insert(id.clone(), Some(snapshot));
                }
            }
        }
    }

    pub async fn shutdown(&mut self) {
        self.shutdown.cancel();
        self.processes.close();
        let processes = self.processes.clone();
        loop {
            tokio::select! {
                biased;
                Some((id, event)) = self.receiver.recv() => {
                    self.apply(&id, event);
                }
                () = processes.wait() => break,
            }
        }
    }

    /// A replacement snapshot of each terminal that changed since the last
    /// call, as the v2 updates the core folds.
    pub(crate) fn changed(&mut self) -> Vec<schema::UpdateSessionNotification> {
        let terminals = &self.terminals;
        self.changed
            .drain()
            .filter_map(|(id, gone)| {
                let Snapshot { session, output } = gone.or_else(|| {
                    let terminal = terminals.get(&id)?;
                    let exit = match &terminal.state {
                        TerminalState::Running { .. } => None,
                        TerminalState::Exited(exit) => exit.clone(),
                    };
                    Some(Snapshot {
                        session: terminal.session.clone(),
                        output: terminal.output.snapshot(exit),
                    })
                })?;
                Some(snapshot_update(&session, &id, output))
            })
            .collect()
    }

    pub fn cancel_session(&self, session: &str) {
        for terminal in self.terminals.values() {
            if terminal.session.0.as_ref() == session {
                terminal.cancel();
            }
        }
    }
}

/// A terminal's output and exit at one point, for the session it belongs to.
struct Snapshot {
    session: SessionId,
    output: TerminalOutputResponse,
}

/// A terminal snapshot as a v2 terminal update.
fn snapshot_update(
    session: &SessionId,
    id: &TerminalId,
    output: TerminalOutputResponse,
) -> schema::UpdateSessionNotification {
    let mut update = schema::TerminalUpdate::new(id.0.to_string());
    let data = base64::engine::general_purpose::STANDARD.encode(output.output.as_bytes());
    update.output = MaybeUndefined::Value(schema::TerminalOutput::new(data));
    if let Some(exit) = output.exit_status {
        let mut status = schema::TerminalExitStatus::new();
        status.exit_code = exit.exit_code.map(i64::from);
        status.signal = exit.signal;
        update.exit_status = MaybeUndefined::Value(status);
    }
    schema::UpdateSessionNotification::new(
        session.0.to_string(),
        schema::SessionUpdate::TerminalUpdate(update),
    )
}

enum Event {
    Output(Vec<u8>),
    Exit(Option<TerminalExitStatus>),
}

struct Output {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl Output {
    const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        let excess = self.bytes.len().saturating_sub(self.limit);
        if excess > 0 {
            let remove = self.bytes[excess..]
                .iter()
                .position(|byte| byte & 0xc0 != 0x80)
                .map_or(self.bytes.len(), |offset| excess + offset);
            self.bytes.drain(..remove);
            self.truncated = true;
        }
    }

    fn snapshot(&self, status: Option<TerminalExitStatus>) -> TerminalOutputResponse {
        let text = String::from_utf8_lossy(&self.bytes);
        let start = text.ceil_char_boundary(text.len().saturating_sub(self.limit));
        TerminalOutputResponse::new(&text[start..], self.truncated || start != 0)
            .exit_status(status)
    }
}

async fn capture(
    mut stream: impl AsyncRead + Unpin,
    send: &mpsc::Sender<(TerminalId, Event)>,
    id: &TerminalId,
) {
    let mut buf = [0; 8192];
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => break,
            Ok(count) => {
                if send
                    .send((id.clone(), Event::Output(buf[..count].to_vec())))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(error) => {
                tracing::warn!(%error, terminal = %id.0, "reading terminal output");
                break;
            }
        }
    }
}

async fn run_terminal(
    mut child: Child,
    mut group: ProcessGroup,
    send: mpsc::Sender<(TerminalId, Event)>,
    id: TerminalId,
    cancel: CancellationToken,
) {
    let stdout = child.stdout.take().expect("piped terminal stdout");
    let stderr = child.stderr.take().expect("piped terminal stderr");
    let streams = async {
        tokio::join!(capture(stdout, &send, &id), capture(stderr, &send, &id));
    };
    let stop = async {
        let exited = tokio::select! {
            result = group.wait_for_exit() => Some(result),
            () = cancel.cancelled() => None,
        };
        match exited {
            Some(Ok(())) | None => {
                group.kill();
                child.wait().await
            }
            Some(Err(error)) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "falling back to direct terminal wait"
                );
                tokio::select! {
                    status = child.wait() => {
                        group.kill();
                        status
                    }
                    () = cancel.cancelled() => {
                        group.kill();
                        child.wait().await
                    }
                }
            }
        }
    };
    let exited = {
        tokio::pin!(streams, stop);
        tokio::select! {
            result = &mut stop => {
                if tokio::time::timeout(DRAIN_GRACE, &mut streams).await.is_err() {
                    tracing::debug!("terminal output did not drain within the grace period");
                }
                result
            }
            () = &mut streams => stop.await,
        }
    };
    let status = exited.ok().map(|exited| {
        let code = exited.code().and_then(|code| u32::try_from(code).ok());
        let signal = exited.signal().map(|signal| signal.to_string());
        TerminalExitStatus::new().exit_code(code).signal(signal)
    });
    if send.send((id, Event::Exit(status))).await.is_err() {
        tracing::debug!("terminal host closed before the exit event");
    }
}

fn unknown_terminal() -> Error {
    Error::invalid_params().data("unknown terminal for this session")
}
