//! Opt-in ACP terminal operations on the client's host.

mod terminals;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
};

use agent_client_protocol::{Error, JsonRpcResponse as _};
use serde_json::Value;
use tokio::{process::Command, sync::watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use self::terminals::{
    Completion, Output, Terminal, TerminalHistory, run_terminal, terminal_snapshot,
};
use crate::{
    process::{ExitWatcher, ProcessGroup, runtime_env},
    schema::{
        AgentRequest, CreateTerminalRequest, CreateTerminalResponse, KillTerminalResponse,
        ReleaseTerminalResponse, SessionId, TerminalId, TerminalOutputResponse,
        WaitForTerminalExitResponse,
    },
};

const OUTPUT_LIMIT: usize = 1024 * 1024;
const OUTPUT_DEFAULT: u64 = 64 * 1024;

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
    terminals: Mutex<HashMap<TerminalId, Terminal>>,
    history: Arc<TerminalHistory>,
    shutdown: CancellationToken,
    processes: TaskTracker,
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
        Ok(Self {
            access,
            cwd: cwd.to_owned(),
            root,
            exits,
            terminals: Mutex::default(),
            shutdown: CancellationToken::new(),
            processes: TaskTracker::new(),
            history: Arc::new(TerminalHistory {
                recent: Mutex::default(),
            }),
        })
    }

    pub async fn handle(&self, request: &AgentRequest, method: &str) -> Result<Value, Error> {
        match request {
            AgentRequest::CreateTerminalRequest(request)
                if self.access == TerminalAccess::Local =>
            {
                CreateTerminalResponse::new(self.create(request.clone()).await?).into_json(method)
            }
            AgentRequest::TerminalOutputRequest(request) => self
                .output(&request.session_id, &request.terminal_id)
                .ok_or_else(unknown_terminal)?
                .into_json(method),
            AgentRequest::WaitForTerminalExitRequest(request) => {
                let mut status =
                    self.terminal(&request.session_id, &request.terminal_id, |terminal| {
                        terminal.status.clone()
                    })?;
                let status = status
                    .wait_for(Option::is_some)
                    .await
                    .map_err(Error::into_internal_error)?
                    .clone();
                WaitForTerminalExitResponse::new(status.ok_or_else(unknown_terminal)?)
                    .into_json(method)
            }
            AgentRequest::KillTerminalRequest(request) => {
                self.terminal(&request.session_id, &request.terminal_id, |terminal| {
                    terminal.cancel.cancel();
                })?;
                KillTerminalResponse::new().into_json(method)
            }
            AgentRequest::ReleaseTerminalRequest(request) => {
                let mut terminals = self.terminals.lock().expect("ACP terminals lock poisoned");
                let terminal = terminals
                    .get(&request.terminal_id)
                    .ok_or_else(unknown_terminal)?;
                if terminal.session != request.session_id {
                    return Err(unknown_terminal());
                }
                terminals.remove(&request.terminal_id);
                drop(terminals);
                ReleaseTerminalResponse::new().into_json(method)
            }
            _ => Err(Error::method_not_found()),
        }
    }

    async fn create(&self, request: CreateTerminalRequest) -> Result<TerminalId, Error> {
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
        let output = Arc::new(Mutex::new(Output {
            limit,
            bytes: Vec::new(),
            truncated: false,
        }));
        let (status_sender, status) = watch::channel(None);
        let id = TerminalId::new(Uuid::new_v4().simple().to_string());
        let session = request.session_id;
        let terminal = Terminal {
            session: session.clone(),
            output: Arc::clone(&output),
            status,
            cancel: cancel.clone(),
        };
        self.terminals
            .lock()
            .expect("ACP terminals lock poisoned")
            .insert(id.clone(), terminal);
        self.processes.spawn(run_terminal(
            child,
            group,
            output,
            status_sender,
            cancel,
            Completion {
                history: Arc::clone(&self.history),
                session,
                id: id.clone(),
            },
        ));
        Ok(id)
    }

    fn terminal<T>(
        &self,
        session: &SessionId,
        id: &TerminalId,
        use_terminal: impl FnOnce(&Terminal) -> T,
    ) -> Result<T, Error> {
        let terminals = self.terminals.lock().expect("ACP terminals lock poisoned");
        let terminal = terminals
            .get(id)
            .filter(|terminal| &terminal.session == session)
            .ok_or_else(unknown_terminal)?;
        let value = use_terminal(terminal);
        drop(terminals);
        Ok(value)
    }

    fn output(&self, session: &SessionId, id: &TerminalId) -> Option<TerminalOutputResponse> {
        self.terminal(session, id, |terminal| {
            let status = terminal.status.borrow().clone();
            terminal_snapshot(&terminal.output, status)
        })
        .ok()
    }

    pub fn tool_output(
        &self,
        session: &SessionId,
        id: &TerminalId,
    ) -> Option<TerminalOutputResponse> {
        self.output(session, id).or_else(|| {
            let recent = self
                .history
                .recent
                .lock()
                .expect("ACP terminal history lock poisoned");
            recent
                .iter()
                .find(|(owner, terminal, _)| owner == session && terminal == id)
                .map(|(_, _, output)| output.clone())
        })
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub async fn wait(&self) {
        self.processes.close();
        self.processes.wait().await;
    }

    pub fn cancel_session(&self, session: &str) {
        for terminal in self
            .terminals
            .lock()
            .expect("ACP terminals lock poisoned")
            .values()
        {
            if terminal.session.0.as_ref() == session {
                terminal.cancel.cancel();
            }
        }
    }
}

fn unknown_terminal() -> Error {
    Error::invalid_params().data("unknown terminal for this session")
}
