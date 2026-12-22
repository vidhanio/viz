//! Multi-environment fleet client and merged state.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use tokio::sync::{Notify, broadcast, watch};
use tokio_util::sync::CancellationToken;
use viz_config::{ConfiguredEndpoint, Endpoint, EnvId, ResolveEndpointError};
use viz_protocol::{
    DirectMethod, HarnessInfo, Hello, SendOutcome, SubscriptionUsage, ThreadId, ThreadStatus,
    ThreadSummary,
};

use crate::{
    client::{
        ClientOptions, ClientState, ConnectionStatus, Notice, OpenSync, PromptSubmission,
        WorkspaceClient,
    },
    config::{ClientConfig, deduplicate_local_endpoints},
    error::{Error, Result},
    key::ThreadKey,
    workspace::{ThreadView, Workspace},
};

const NOTICE_CAPACITY: usize = 128;

/// One environment's merged connection state and workspace mirror.
#[derive(Debug, Clone)]
pub struct EnvState {
    pub id: EnvId,
    pub endpoint: Endpoint,
    pub local: bool,
    pub status: ConnectionStatus,
    pub workspace: Workspace,
    pub workspace_rev: u64,
    /// Last known canonical `Hello.environment` name, retained while the
    /// environment is reconnecting.
    pub canonical_environment: Option<String>,
}

impl EnvState {
    /// The server handshake when this environment is connected.
    #[must_use]
    pub const fn hello(&self) -> Option<&Hello> {
        match &self.status {
            ConnectionStatus::Connected { hello } => Some(hello),
            ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. } => None,
        }
    }

    /// Whether this environment currently has a live connection.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.hello().is_some()
    }

    /// This environment's connection lifecycle.
    #[must_use]
    pub const fn status(&self) -> &ConnectionStatus {
        &self.status
    }

    /// Workspace revision mirrored from [`Workspace::workspace_rev`].
    #[must_use]
    pub const fn workspace_rev(&self) -> u64 {
        self.workspace_rev
    }

    /// Last known canonical `Hello.environment` name, from the live handshake
    /// when connected or retained across reconnect transitions.
    #[must_use]
    pub fn environment_name(&self) -> Option<&str> {
        self.hello()
            .map_or(self.canonical_environment.as_deref(), |hello| {
                Some(hello.environment.as_str())
            })
    }
}

/// A notice tagged with the environment that emitted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetNotice {
    pub env: EnvId,
    pub notice: Notice,
}

impl From<FleetNotice> for Notice {
    fn from(notice: FleetNotice) -> Self {
        notice.notice
    }
}

/// Merged state across every configured environment.
#[derive(Debug, Clone)]
pub struct FleetState {
    pub envs: Vec<EnvState>,
    pub default_env: EnvId,
    pub fleet_rev: u64,
}

impl FleetState {
    #[must_use]
    pub const fn new(envs: Vec<EnvState>, default_env: EnvId) -> Self {
        Self {
            envs,
            default_env,
            fleet_rev: 0,
        }
    }

    /// The default environment used for new threads and tabs.
    #[must_use]
    pub const fn default_env(&self) -> &EnvId {
        &self.default_env
    }

    /// Every configured environment in local-first configured order.
    #[must_use]
    pub fn envs(&self) -> &[EnvState] {
        &self.envs
    }

    /// State for one environment.
    #[must_use]
    pub fn env(&self, id: &EnvId) -> Option<&EnvState> {
        self.envs.iter().find(|env| &env.id == id)
    }

    /// Loaded view for one thread across environments.
    #[must_use]
    pub fn thread(&self, key: &ThreadKey) -> Option<&ThreadView> {
        self.env(&key.env)?.workspace.thread(&key.id)
    }

    /// Snapshot summary for one thread across environments.
    #[must_use]
    pub fn summary(&self, key: &ThreadKey) -> Option<&ThreadSummary> {
        self.env(&key.env)?.workspace.thread_summary(&key.id)
    }

    /// Canonical live status for one thread across environments, preferring
    /// the loaded view's detail over the snapshot summary.
    #[must_use]
    pub fn status(&self, key: &ThreadKey) -> Option<ThreadStatus> {
        self.thread(key)
            .map(|view| view.detail().summary.status)
            .or_else(|| self.summary(key).map(|summary| summary.status))
    }

    /// Resolves an environment name to its configured [`EnvId`], matching
    /// either the configured id itself or the connected daemon's handshake
    /// `Hello.environment`.
    ///
    /// A local daemon may use a canonical handshake name (for example
    /// `"workstation"`) while the fleet keys it as [`EnvId::local`], and
    /// `ThreadRef.env` records the handshake name. Resolving through this
    /// helper keeps thread parent links and `TaskResult` children anchored to
    /// the fleet key.
    #[must_use]
    pub fn resolve_env(&self, name: &str) -> Option<&EnvId> {
        self.envs
            .iter()
            .find(|env| env.id.as_str() == name)
            .or_else(|| {
                self.envs
                    .iter()
                    .find(|env| env.environment_name() == Some(name))
            })
            .map(|env| &env.id)
    }

    /// Whether the thread is actively executing (working, steering, waiting
    /// for an answer, or holding a running turn).
    #[must_use]
    pub fn is_busy(&self, key: &ThreadKey) -> bool {
        self.thread(key)
            .is_some_and(|view| view.detail().running_turn.is_some())
            || matches!(
                self.status(key),
                Some(
                    ThreadStatus::Working | ThreadStatus::Steering | ThreadStatus::WaitingQuestion
                )
            )
    }

    /// Monotonic revision bumped whenever any environment's state updates.
    #[must_use]
    pub const fn fleet_rev(&self) -> u64 {
        self.fleet_rev
    }
}

/// Cloneable handle to every configured environment's connection task.
#[derive(Debug, Clone)]
pub struct FleetClient {
    inner: Arc<Handle>,
}

#[derive(Debug)]
struct Handle {
    envs: Vec<EnvClient>,
    default_env: EnvId,
    state: watch::Receiver<Arc<FleetState>>,
    notices: broadcast::Sender<FleetNotice>,
    cancel: CancellationToken,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel.cancel();
        for env in &self.envs {
            env.client.close();
        }
    }
}

#[derive(Debug, Clone)]
struct EnvClient {
    id: EnvId,
    client: WorkspaceClient,
}

impl FleetClient {
    /// Connects one [`WorkspaceClient`] per configured endpoint and begins
    /// merging their state and notices into one fleet watch.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "one constructor wires every environment client and merger task together"
    )]
    pub fn connect(
        endpoints: Vec<ConfiguredEndpoint>,
        default_env: EnvId,
        options: ClientOptions,
    ) -> Self {
        let endpoints = deduplicate_local_endpoints(endpoints);
        let default_env = if endpoints.iter().any(|target| target.id == default_env) {
            default_env
        } else if default_env == EnvId::local() {
            endpoints
                .iter()
                .find(|target| target.local)
                .map_or(default_env, |target| target.id.clone())
        } else {
            default_env
        };
        let mut env_clients = Vec::with_capacity(endpoints.len());
        let mut initial_envs = Vec::with_capacity(endpoints.len());
        let mut state_receivers = Vec::with_capacity(endpoints.len());
        for configured in endpoints {
            let client = WorkspaceClient::connect(configured.endpoint.clone(), options);
            let mut state = client.state();
            let snapshot = state.borrow_and_update().clone();
            initial_envs.push(EnvState {
                id: configured.id.clone(),
                endpoint: configured.endpoint,
                local: configured.local,
                status: snapshot.connection.clone(),
                workspace: snapshot.workspace.clone(),
                workspace_rev: snapshot.workspace.workspace_rev(),
                canonical_environment: known_environment(&snapshot.connection),
            });
            state_receivers.push((state.clone(), state));
            env_clients.push(EnvClient {
                id: configured.id,
                client,
            });
        }
        let initial = Arc::new(FleetState::new(initial_envs, default_env.clone()));
        let (state_tx, state_rx) = watch::channel(Arc::clone(&initial));
        let (notice_tx, _) = broadcast::channel(NOTICE_CAPACITY);
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        let mut merger_states = Vec::with_capacity(state_receivers.len());
        for (watcher, merger) in state_receivers {
            spawn_state_watcher(watcher, Arc::clone(&notify), cancel.clone());
            merger_states.push(merger);
        }
        for env in &env_clients {
            spawn_notice_pump(
                env.id.clone(),
                env.client.subscribe_notices(),
                notice_tx.clone(),
                cancel.clone(),
            );
        }
        let fleet = initial.as_ref().clone();
        tokio::spawn(run_merger(
            fleet,
            state_tx,
            merger_states,
            notify,
            cancel.clone(),
        ));
        Self {
            inner: Arc::new(Handle {
                envs: env_clients,
                default_env,
                state: state_rx,
                notices: notice_tx,
                cancel,
            }),
        }
    }

    /// Connects every endpoint resolved from `[environments]` using
    /// [`ClientConfig::endpoints`]; `[client] environment` selects the
    /// default environment when set.
    ///
    /// # Errors
    /// Returns configuration or endpoint resolution errors.
    pub fn connect_config(config: Option<&Path>, options: ClientOptions) -> Result<Self> {
        let endpoints = ClientConfig::endpoints(config)?;
        let client = ClientConfig::load(config)?;
        let default_env = match client.environment {
            None => endpoints
                .iter()
                .find(|target| target.local)
                .map_or_else(EnvId::local, |target| target.id.clone()),
            Some(name) => {
                let id = EnvId::parse(&name).map_err(|_error| {
                    Error::Endpoint(ResolveEndpointError::Unknown(name.clone()))
                })?;
                if endpoints.iter().any(|target| target.id == id) {
                    id
                } else if id == EnvId::local()
                    && let Some(local) = endpoints.iter().find(|target| target.local)
                {
                    local.id.clone()
                } else {
                    return Err(Error::Endpoint(ResolveEndpointError::Unknown(name)));
                }
            }
        };
        Ok(Self::connect(endpoints, default_env, options))
    }

    /// The latest merged fleet state snapshot.
    #[must_use]
    pub fn state(&self) -> Arc<FleetState> {
        self.inner.state.borrow().clone()
    }

    /// Subscribes to merged state updates.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Arc<FleetState>> {
        self.inner.state.clone()
    }

    /// Subscribes to notices from every environment, tagged with their env.
    #[must_use]
    pub fn subscribe_notices(&self) -> broadcast::Receiver<FleetNotice> {
        self.inner.notices.subscribe()
    }

    /// The default environment.
    #[must_use]
    pub fn default_env(&self) -> &EnvId {
        &self.inner.default_env
    }

    /// The per-environment connection handle, if configured.
    #[must_use]
    pub fn client(&self, id: &EnvId) -> Option<WorkspaceClient> {
        self.env(id).map(|env| env.client.clone())
    }

    fn env(&self, id: &EnvId) -> Option<&EnvClient> {
        self.inner.envs.iter().find(|env| &env.id == id)
    }

    fn require_env(&self, id: &EnvId) -> Result<WorkspaceClient> {
        self.env(id)
            .map(|env| env.client.clone())
            .ok_or_else(|| Error::UnknownEnv(id.clone()))
    }

    /// Sends one typed RPC to `env`'s live connection without blocking other
    /// environments.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`], transport, server, or connection errors.
    pub async fn call<M: DirectMethod>(&self, env: &EnvId, params: M) -> Result<M::Output> {
        self.require_env(env)?.call(params).await
    }

    /// Opens a thread on its addressed environment.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`], transport, server, or connection errors.
    pub async fn open_thread(&self, key: &ThreadKey) -> Result<()> {
        self.require_env(&key.env)?
            .open_thread(key.id.clone())
            .await
    }

    /// Closes a thread on its addressed environment.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`], transport, server, or connection errors.
    pub async fn close_thread(&self, key: &ThreadKey) -> Result<()> {
        self.require_env(&key.env)?
            .close_thread(key.id.clone())
            .await
    }

    /// Reconciles `env`'s desired open thread set, returning a handle that
    /// awaits any newly attempted opens. Call synchronously so mailbox order
    /// matches tab intent order.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`] or [`Error::NotConnected`].
    pub fn sync_open_threads(&self, env: &EnvId, desired: BTreeSet<ThreadId>) -> Result<OpenSync> {
        self.require_env(env)?.sync_open_threads(desired)
    }

    /// Loads one older entry page for a thread on its addressed environment.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`], transport, server, or connection errors.
    pub async fn load_older(&self, key: &ThreadKey) -> Result<bool> {
        self.require_env(&key.env)?.load_older(key.id.clone()).await
    }

    /// Sends a prompt to a thread on `env`.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`], transport, server, or connection errors.
    pub async fn send(&self, env: &EnvId, submission: PromptSubmission) -> Result<SendOutcome> {
        self.require_env(env)?.send(submission).await
    }

    /// Refreshes subscription usage on `env`.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`], transport, server, or connection errors.
    pub async fn refresh_subscriptions(&self, env: &EnvId) -> Result<Vec<SubscriptionUsage>> {
        self.require_env(env)?.refresh_subscriptions().await
    }

    /// Re-probes the harness catalog on `env`.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`], transport, server, or connection errors.
    pub async fn refresh_harnesses(&self, env: &EnvId) -> Result<Vec<HarnessInfo>> {
        self.require_env(env)?.refresh_harnesses().await
    }

    /// Forces `env` to redial its daemon now.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`] when `env` is not configured.
    pub fn reconnect(&self, env: &EnvId) -> Result<()> {
        self.require_env(env)?.reconnect();
        Ok(())
    }

    /// Waits until `env` reaches its first connected state.
    ///
    /// # Errors
    /// Returns [`Error::UnknownEnv`] or [`Error::NotConnected`].
    pub async fn wait_connected(&self, env: &EnvId) -> Result<Hello> {
        self.require_env(env)?.wait_connected().await
    }

    /// Cancels every environment connection and the merge tasks.
    pub fn shutdown(&self) {
        self.inner.cancel.cancel();
        for env in &self.inner.envs {
            env.client.close();
        }
    }
}

fn spawn_state_watcher(
    mut state: watch::Receiver<Arc<ClientState>>,
    notify: Arc<Notify>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                changed = state.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    notify.notify_one();
                }
            }
        }
    });
}

fn spawn_notice_pump(
    env: EnvId,
    mut notices: broadcast::Receiver<Notice>,
    fleet: broadcast::Sender<FleetNotice>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                received = notices.recv() => match received {
                    Ok(notice) => {
                        let _sent = fleet.send(FleetNotice { env: env.clone(), notice });
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    });
}

async fn run_merger(
    mut fleet: FleetState,
    state_tx: watch::Sender<Arc<FleetState>>,
    mut states: Vec<watch::Receiver<Arc<ClientState>>>,
    notify: Arc<Notify>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = notify.notified() => {
                let mut changed = false;
                for (index, state) in states.iter_mut().enumerate() {
                    if state.has_changed().unwrap_or(false) {
                        let current = state.borrow_and_update().clone();
                        if let Some(env) = fleet.envs.get_mut(index) {
                            if let Some(environment) = known_environment(&current.connection) {
                                env.canonical_environment = Some(environment);
                            }
                            env.status = current.connection.clone();
                            env.workspace = current.workspace.clone();
                            env.workspace_rev = env.workspace.workspace_rev();
                            changed = true;
                        }
                    }
                }
                if changed {
                    fleet.fleet_rev = fleet.fleet_rev.saturating_add(1);
                    let _previous = state_tx.send_replace(Arc::new(fleet.clone()));
                }
            }
        }
    }
}

fn known_environment(status: &ConnectionStatus) -> Option<String> {
    match status {
        ConnectionStatus::Connected { hello } => Some(hello.environment.clone()),
        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. } => None,
    }
}
