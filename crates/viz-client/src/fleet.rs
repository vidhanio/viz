//! Multi-environment fleet client and merged state.

use std::{path::Path, sync::Arc};

use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use viz_config::{Component, ConfiguredEndpoint, Endpoint, EnvId, ResolveEndpointError};
use viz_protocol::{
    DirectMethod, HarnessInfo, Hello, SendOutcome, SubscriptionUsage, ThreadSummary,
};

use crate::{
    client::{
        ClientOptions, ClientState, ConnectionStatus, Notice, PromptSubmission, WorkspaceClient,
    },
    config::ClientConfig,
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
    pub const fn connection(&self) -> &ConnectionStatus {
        &self.status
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

struct StateUpdate {
    index: usize,
    state: Arc<ClientState>,
}

impl FleetClient {
    /// Connects one [`WorkspaceClient`] per configured endpoint and begins
    /// merging their state and notices into one fleet watch.
    #[must_use]
    pub fn new(
        endpoints: Vec<ConfiguredEndpoint>,
        default_env: EnvId,
        options: ClientOptions,
    ) -> Self {
        let mut env_clients = Vec::with_capacity(endpoints.len());
        let mut initial_envs = Vec::with_capacity(endpoints.len());
        for configured in endpoints {
            let client = WorkspaceClient::connect(configured.endpoint.clone(), options);
            let snapshot = client.snapshot();
            initial_envs.push(EnvState {
                id: configured.id.clone(),
                endpoint: configured.endpoint,
                local: configured.local,
                status: snapshot.connection.clone(),
                workspace: snapshot.workspace.clone(),
                workspace_rev: snapshot.workspace.workspace_rev(),
            });
            env_clients.push(EnvClient {
                id: configured.id,
                client,
            });
        }
        let initial = Arc::new(FleetState {
            envs: initial_envs,
            default_env: default_env.clone(),
            fleet_rev: 0,
        });
        let (state_tx, state_rx) = watch::channel(Arc::clone(&initial));
        let (notice_tx, _) = broadcast::channel(NOTICE_CAPACITY);
        let cancel = CancellationToken::new();
        let (update_tx, update_rx) = mpsc::unbounded_channel();
        for (index, env) in env_clients.iter().enumerate() {
            spawn_state_watcher(index, env.client.state(), update_tx.clone(), cancel.clone());
            spawn_notice_pump(
                env.id.clone(),
                env.client.subscribe_notices(),
                notice_tx.clone(),
                cancel.clone(),
            );
        }
        drop(update_tx);
        let fleet = initial.as_ref().clone();
        tokio::spawn(run_merger(fleet, state_tx, update_rx, cancel.clone()));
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

    /// Alias for [`Self::new`] mirroring [`WorkspaceClient::connect`].
    #[must_use]
    pub fn connect(
        endpoints: Vec<ConfiguredEndpoint>,
        default_env: EnvId,
        options: ClientOptions,
    ) -> Self {
        Self::new(endpoints, default_env, options)
    }

    /// Connects every endpoint resolved from `[environments]` using
    /// [`ClientConfig::endpoints`]; `[client] environment` selects the
    /// default environment when set.
    ///
    /// # Errors
    /// Returns configuration or endpoint resolution errors.
    pub fn connect_config(config: Option<&Path>, options: ClientOptions) -> Result<Self> {
        let endpoints = ClientConfig::endpoints(config)?;
        let client: ClientConfig = Component::Client.load(config)?;
        let default_env = match client.environment {
            None => EnvId::local(),
            Some(name) => {
                let id = EnvId::parse(&name).map_err(|_error| {
                    Error::Endpoint(ResolveEndpointError::Unknown(name.clone()))
                })?;
                if endpoints.iter().any(|target| target.id == id) {
                    id
                } else {
                    return Err(Error::Endpoint(ResolveEndpointError::Unknown(name)));
                }
            }
        };
        Ok(Self::new(endpoints, default_env, options))
    }

    /// The latest merged fleet state snapshot.
    #[must_use]
    pub fn state(&self) -> Arc<FleetState> {
        self.inner.state.borrow().clone()
    }

    /// Alias for [`Self::state`].
    #[must_use]
    pub fn snapshot(&self) -> Arc<FleetState> {
        self.state()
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
    index: usize,
    mut state: watch::Receiver<Arc<ClientState>>,
    updates: mpsc::UnboundedSender<StateUpdate>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            let current = { state.borrow_and_update().clone() };
            if updates
                .send(StateUpdate {
                    index,
                    state: current,
                })
                .is_err()
            {
                return;
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                changed = state.changed() => if changed.is_err() { return; },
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
    mut updates: mpsc::UnboundedReceiver<StateUpdate>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            update = updates.recv() => {
                let Some(update) = update else { return; };
                let Some(env) = fleet.envs.get_mut(update.index) else {
                    continue;
                };
                env.status = update.state.connection.clone();
                env.workspace = update.state.workspace.clone();
                env.workspace_rev = env.workspace.workspace_rev();
                fleet.fleet_rev = fleet.fleet_rev.saturating_add(1);
                let _previous = state_tx.send_replace(Arc::new(fleet.clone()));
            }
        }
    }
}
