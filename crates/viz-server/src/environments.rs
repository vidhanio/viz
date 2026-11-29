//! Owning authenticated control and content links between environments.
//!
//! Each configured remote peer is owned by a single [`PeerLink`] background
//! actor tied to server shutdown. Callers observe its [`LinkState`] over a
//! `watch` channel and never open competing control connections. Failed dials
//! back off exponentially with jitter (`1s -> 2s -> 4s -> 8s -> 16s -> 30s`)
//! and transition to a terminal [`LinkState::Stalled`] state after sustained
//! failures or immediately on permanent SSH/auth/protocol/environment errors so
//! unreachable peers do not spin SSH processes indefinitely.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use tokio::{
    sync::{Mutex, Notify, Semaphore, watch},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_client::{Client, ContentClient, Endpoint, PeerIdentity};
use viz_protocol::{ClientInfo, ClientKind, Method};

use crate::{
    config::Config,
    error::Error,
    wire::{Environment, EnvironmentStatus},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const RPC_TIMEOUT: Duration = Duration::from_secs(8);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent short control RPCs and content uploads per peer.
const MAX_PEER_CONCURRENCY: usize = 8;
/// Concurrent long-poll progress requests per peer. Kept separate from
/// [`MAX_PEER_CONCURRENCY`] so `8 + 24 = 32` stays within the server's
/// `MAX_CONTROL_REQUESTS` while long-polls never block short control calls.
const MAX_LONG_POLL_CONCURRENCY: usize = 24;
const BACKOFF_BASE: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Backoff retries (`1s -> 2s -> 4s -> 8s -> 16s -> 30s`, ~61s total) before
/// entering [`LinkState::Stalled`].
const MAX_BACKOFF_RETRIES: u32 = 6;
/// Minimum elapsed time in [`LinkState::Stalled`] before a passive
/// `ListEnvironments` probe wakes the link for a fresh reconnect cycle.
const STALLED_PROBE_COOLDOWN: Duration = Duration::from_secs(60);

/// Lifecycle of a single remote peer's owning control link.
#[derive(Debug, Clone)]
pub(crate) enum LinkState {
    Disconnected,
    Connecting,
    Connected(Client),
    Reconnecting {
        #[expect(dead_code, reason = "retained for structured state diagnostics")]
        attempt: u32,
        #[expect(dead_code, reason = "retained for structured state diagnostics")]
        next_retry: Instant,
    },
    Stalled {
        error: String,
        since: Instant,
    },
}

impl LinkState {
    pub(crate) fn is_connected(&self) -> bool {
        matches!(self, Self::Connected(client) if !client.is_closed())
    }

    pub(crate) fn client(&self) -> Option<Client> {
        match self {
            Self::Connected(client) if !client.is_closed() => Some(client.clone()),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Peer {
    pub(crate) endpoint: Endpoint,
    state: watch::Sender<LinkState>,
    wake: Arc<Notify>,
    probe: Arc<Notify>,
    content: Arc<Mutex<Option<ContentClient>>>,
    permits: Semaphore,
    long_poll_permits: Semaphore,
}

#[derive(Debug)]
pub(crate) struct Peers {
    pub(crate) local: String,
    entries: BTreeMap<String, Peer>,
}

impl Peers {
    pub(crate) fn new(config: &Config) -> Self {
        let entries = config
            .environments
            .iter()
            .map(|(id, endpoint)| {
                let (state, _) = watch::channel(LinkState::Disconnected);
                (
                    id.clone(),
                    Peer {
                        endpoint: endpoint.clone(),
                        state,
                        wake: Arc::new(Notify::new()),
                        probe: Arc::new(Notify::new()),
                        content: Arc::new(Mutex::new(None)),
                        permits: Semaphore::new(MAX_PEER_CONCURRENCY),
                        long_poll_permits: Semaphore::new(MAX_LONG_POLL_CONCURRENCY),
                    },
                )
            })
            .collect();
        Self {
            local: config.environment.clone(),
            entries,
        }
    }

    /// Spawns one owning [`PeerLink`] task per configured remote peer, tied to
    /// `stop`.
    pub(crate) fn resume(&self, stop: &CancellationToken) -> TaskTracker {
        let tracker = TaskTracker::new();
        for (id, peer) in &self.entries {
            let link = PeerLink {
                local: self.local.clone(),
                id: id.clone(),
                endpoint: peer.endpoint.clone(),
                state: peer.state.clone(),
                wake: Arc::clone(&peer.wake),
                probe: Arc::clone(&peer.probe),
                content: Arc::clone(&peer.content),
            };
            let stop = stop.clone();
            tracker.spawn(async move {
                link.run(stop).await;
            });
        }
        tracker.close();
        tracker
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Peer> {
        self.entries.get(id)
    }

    pub(crate) fn reachable(&self, id: &str) -> bool {
        id == self.local
            || self
                .get(id)
                .is_some_and(|peer| peer.state.borrow().is_connected())
    }

    /// Subscribes to a remote peer's [`LinkState`] watch channel.
    pub(crate) fn subscribe(&self, id: &str) -> Option<watch::Receiver<LinkState>> {
        self.get(id).map(|peer| peer.state.subscribe())
    }

    /// Explicitly wakes a remote peer link (e.g. for a new delegation or
    /// successful proxy connect), bypassing backoff and stall cooldowns.
    pub(crate) fn wake(&self, id: &str) {
        if let Some(peer) = self.get(id) {
            peer.wake.notify_one();
        }
    }

    /// Closes the current control link for `id` so its owning actor reconnects.
    pub(crate) fn disconnect(&self, id: &str) {
        if let Some(peer) = self.get(id)
            && let Some(client) = peer.state.borrow().client()
        {
            client.close();
        }
    }

    /// Returns the local environment and every configured peer's current link
    /// status immediately without blocking on dead peers. Probes disconnected
    /// or cooldown-elapsed stalled peers with a single non-duplicating wake.
    pub(crate) fn list(&self) -> Vec<Environment> {
        let mut list = Vec::with_capacity(self.entries.len() + 1);
        list.push(Environment {
            id: self.local.clone(),
            url: None,
            status: EnvironmentStatus::Local,
        });
        for (id, peer) in &self.entries {
            let state = peer.state.borrow().clone();
            let reachable = state.is_connected();
            match state {
                LinkState::Disconnected => peer.probe.notify_one(),
                LinkState::Stalled { since, .. } if since.elapsed() >= STALLED_PROBE_COOLDOWN => {
                    peer.probe.notify_one();
                }
                LinkState::Connecting
                | LinkState::Connected(_)
                | LinkState::Reconnecting { .. }
                | LinkState::Stalled { .. } => {}
            }
            list.push(Environment {
                id: id.clone(),
                url: Some(peer.endpoint.to_string()),
                status: if reachable {
                    EnvironmentStatus::Reachable
                } else {
                    EnvironmentStatus::Unreachable
                },
            });
        }
        list
    }

    /// Calls a short control RPC on peer `id`, waking a disconnected or stalled
    /// link once for direct operator/tool requests.
    pub(crate) async fn call<M: Method>(
        &self,
        id: &str,
        params: &M,
        extra_wait: Duration,
    ) -> Result<M::Response, Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let reply = async {
            let client = peer.control(true).await?;
            execute_rpc(&client, params, RPC_TIMEOUT + extra_wait).await
        }
        .await;
        Self::finish(id, reply)
    }

    /// Calls a peer RPC using the current link without waking a stalled peer,
    /// used by background task supervision so stalled peers are never hammered.
    pub(crate) async fn call_if_connected<M: Method>(
        &self,
        id: &str,
        params: &M,
        extra_wait: Duration,
    ) -> Result<M::Response, Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let reply = async {
            let client = peer.control(false).await?;
            execute_rpc(&client, params, RPC_TIMEOUT + extra_wait).await
        }
        .await;
        Self::finish(id, reply)
    }

    /// Calls a long-polling progress RPC on peer `id` using a dedicated permit
    /// pool so long-polls never starve short control RPCs.
    pub(crate) async fn call_long_poll<M: Method>(
        &self,
        id: &str,
        params: &M,
        extra_wait: Duration,
    ) -> Result<M::Response, Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .long_poll_permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let reply = async {
            let client = peer.control(false).await?;
            execute_rpc(&client, params, RPC_TIMEOUT + extra_wait).await
        }
        .await;
        Self::finish(id, reply)
    }

    /// Stages a raw blob over the peer's content link before a task claims it.
    pub(crate) async fn push_blob(&self, id: &str, sha: &str, bytes: Vec<u8>) -> Result<(), Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let reply = async {
            let _ = peer.control(false).await?;
            let client = peer.content(self.identity(id)).await?;
            match timeout(
                UPLOAD_TIMEOUT,
                client.stage_blob(sha, "application/octet-stream", &bytes),
            )
            .await
            {
                Ok(result) => Ok::<_, PeerRpcError>(result?),
                Err(error) => {
                    client.close();
                    Err(error.into())
                }
            }
        }
        .await;
        let uploaded = Self::finish(id, reply)?;
        if uploaded.reference.blob.as_str() != sha {
            return Err(Error::invalid(format!(
                "environment {id} returned the wrong uploaded blob digest"
            )));
        }
        Ok(())
    }

    pub(crate) async fn read_entry(
        &self,
        id: &str,
        thread: viz_protocol::ThreadId,
        entry: viz_protocol::EntryId,
    ) -> Result<viz_protocol::Entry, Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let reply = async {
            let _ = peer.control(true).await?;
            let client = peer.content(self.identity(id)).await?;
            timeout(
                RPC_TIMEOUT,
                client.get_entry(thread, entry, viz_protocol::limits::ATTACHMENT_TOTAL_BYTES),
            )
            .await?
            .map_err(PeerRpcError::from)
        }
        .await;
        let bytes = Self::finish(id, reply)?;
        Ok(viz_protocol::Entry {
            id: entry,
            full: None,
            data: serde_json::from_slice(&bytes).map_err(Error::corrupt)?,
        })
    }

    fn require(&self, id: &str) -> Result<&Peer, Error> {
        self.get(id)
            .ok_or_else(|| Error::unavailable(format!("unknown environment {id}")))
    }

    fn identity<'a>(&'a self, destination: &'a str) -> PeerIdentity<'a> {
        PeerIdentity {
            source: &self.local,
            destination,
            delegation: true,
        }
    }

    fn finish<T>(id: &str, result: Result<T, PeerRpcError>) -> Result<T, Error> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => Err(Self::finish_error(id, error)),
        }
    }

    fn finish_error(id: &str, error: PeerRpcError) -> Error {
        if let PeerRpcError::Client(viz_client::Error::Rpc { code, message, .. }) = error {
            crate::wire::peer_error(code, &message)
        } else {
            Error::PeerTransport {
                environment: id.to_owned(),
                source: error,
            }
        }
    }
}

async fn execute_rpc<M: Method>(
    client: &Client,
    params: &M,
    wait: Duration,
) -> Result<M::Response, PeerRpcError> {
    match timeout(wait, client.request(params)).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(error)) => {
            if matches!(error, viz_client::Error::Closed) {
                client.close();
            }
            Err(error.into())
        }
        Err(elapsed) => {
            client.close();
            Err(elapsed.into())
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PeerRpcError {
    #[error("peer concurrency closed")]
    Closed(#[from] tokio::sync::AcquireError),
    #[error("peer request timed out")]
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error("peer link is stalled: {0}")]
    Stalled(String),
    #[error("peer link is unavailable")]
    Unavailable,
    #[error(transparent)]
    Client(#[from] viz_client::Error),
}

impl Peer {
    async fn control(&self, wake_if_needed: bool) -> Result<Client, PeerRpcError> {
        let mut rx = self.state.subscribe();
        let mut connecting = {
            let current = rx.borrow_and_update().clone();
            if let Some(client) = current.client() {
                return Ok(client);
            }
            if !wake_if_needed {
                return match current {
                    LinkState::Stalled { error, .. } => Err(PeerRpcError::Stalled(error)),
                    _ => Err(PeerRpcError::Unavailable),
                };
            }
            let connecting = matches!(current, LinkState::Connecting);
            if !connecting {
                self.wake.notify_one();
            }
            connecting
        };
        let waited = timeout(CONNECT_TIMEOUT, async {
            loop {
                if rx.changed().await.is_err() {
                    return Err(PeerRpcError::Unavailable);
                }
                let state = rx.borrow_and_update().clone();
                match state {
                    LinkState::Connected(client) if !client.is_closed() => return Ok(client),
                    LinkState::Stalled { error, .. } => return Err(PeerRpcError::Stalled(error)),
                    LinkState::Reconnecting { .. } if connecting => {
                        return Err(PeerRpcError::Unavailable);
                    }
                    LinkState::Connecting => connecting = true,
                    LinkState::Disconnected
                    | LinkState::Reconnecting { .. }
                    | LinkState::Connected(_) => {}
                }
            }
        })
        .await;
        match waited {
            Ok(result) => result,
            Err(elapsed) => Err(elapsed.into()),
        }
    }

    async fn content(&self, identity: PeerIdentity<'_>) -> Result<ContentClient, PeerRpcError> {
        let mut link = self.content.lock().await;
        if let Some(client) = link.as_ref().filter(|client| !client.is_closed()) {
            return Ok(client.clone());
        }
        let client = timeout(
            CONNECT_TIMEOUT,
            ContentClient::connect_peer(&self.endpoint, peer_info(), identity),
        )
        .await??;
        *link = Some(client.clone());
        drop(link);
        Ok(client)
    }
}

/// Owning background actor for one remote peer's control link.
struct PeerLink {
    local: String,
    id: String,
    endpoint: Endpoint,
    state: watch::Sender<LinkState>,
    wake: Arc<Notify>,
    probe: Arc<Notify>,
    content: Arc<Mutex<Option<ContentClient>>>,
}

impl PeerLink {
    async fn run(self, stop: CancellationToken) {
        let mut attempts: u32 = 0;
        let mut immediate = true;
        loop {
            if stop.is_cancelled() {
                break;
            }
            if !immediate && !self.wait_wake(&stop, &mut attempts).await {
                break;
            }
            immediate = false;
            self.state.send_replace(LinkState::Connecting);
            let identity = PeerIdentity {
                source: &self.local,
                destination: &self.id,
                delegation: true,
            };
            let dial = timeout(
                CONNECT_TIMEOUT,
                Client::connect_peer(&self.endpoint, peer_info(), identity),
            );
            let connected = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                result = dial => result,
            };
            match connected {
                Ok(Ok(client)) => {
                    attempts = 0;
                    tracing::info!(peer = %self.id, "peer control link connected");
                    self.state
                        .send_replace(LinkState::Connected(client.clone()));
                    tokio::select! {
                        biased;
                        () = stop.cancelled() => {
                            client.close();
                            break;
                        }
                        () = client.closed() => {}
                    }
                    self.close_content().await;
                    tracing::warn!(peer = %self.id, "peer control link closed");
                    immediate = self
                        .handle_transient_failure("connection closed", &mut attempts, &stop)
                        .await;
                }
                Ok(Err(error)) if error.is_permanent() => {
                    self.close_content().await;
                    let message = error.to_string();
                    tracing::warn!(
                        peer = %self.id,
                        error = %message,
                        "peer control link stalled on permanent error"
                    );
                    self.state.send_replace(LinkState::Stalled {
                        error: message,
                        since: Instant::now(),
                    });
                }
                Ok(Err(error)) => {
                    self.close_content().await;
                    immediate = self
                        .handle_transient_failure(&error.to_string(), &mut attempts, &stop)
                        .await;
                }
                Err(_) => {
                    self.close_content().await;
                    immediate = self
                        .handle_transient_failure("connect timed out", &mut attempts, &stop)
                        .await;
                }
            }
        }
        self.close_content().await;
        self.state.send_replace(LinkState::Disconnected);
    }

    async fn wait_wake(&self, stop: &CancellationToken, attempts: &mut u32) -> bool {
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return false,
                () = self.wake.notified() => {
                    *attempts = 0;
                    return true;
                }
                () = self.probe.notified() => {
                    let allowed = match &*self.state.borrow() {
                        LinkState::Disconnected => true,
                        LinkState::Stalled { since, .. } => {
                            since.elapsed() >= STALLED_PROBE_COOLDOWN
                        }
                        LinkState::Connecting
                        | LinkState::Connected(_)
                        | LinkState::Reconnecting { .. } => false,
                    };
                    if allowed {
                        *attempts = 0;
                        return true;
                    }
                }
            }
        }
    }

    async fn handle_transient_failure(
        &self,
        error: &str,
        attempts: &mut u32,
        stop: &CancellationToken,
    ) -> bool {
        *attempts = attempts.saturating_add(1);
        if *attempts > MAX_BACKOFF_RETRIES {
            tracing::warn!(
                peer = %self.id,
                attempts = *attempts,
                %error,
                "peer control link stalled after sustained failures"
            );
            self.state.send_replace(LinkState::Stalled {
                error: error.to_owned(),
                since: Instant::now(),
            });
            return false;
        }
        let delay = backoff_delay(*attempts);
        let next_retry = Instant::now() + delay;
        tracing::debug!(
            peer = %self.id,
            attempt = *attempts,
            delay_ms = delay.as_millis(),
            %error,
            "scheduling peer reconnect"
        );
        self.state.send_replace(LinkState::Reconnecting {
            attempt: *attempts,
            next_retry,
        });
        tokio::select! {
            biased;
            () = stop.cancelled() => false,
            () = self.wake.notified() => {
                *attempts = 0;
                true
            }
            () = sleep_until(next_retry) => true,
        }
    }

    async fn close_content(&self) {
        let client = self.content.lock().await.take();
        if let Some(client) = client {
            client.close();
        }
    }
}

/// Computes bounded exponential backoff (`1s -> 2s -> 4s -> 8s -> 16s -> 30s`)
/// with ±20% jitter seeded from a random UUID so multiple peers do not
/// synchronize retries.
fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(5);
    let base = BACKOFF_BASE.saturating_mul(1u32 << shift).min(BACKOFF_MAX);
    let noise = uuid::Uuid::new_v4();
    let raw = u16::from_le_bytes([noise.as_bytes()[0], noise.as_bytes()[1]]);
    let factor_milli = 800 + (u64::from(raw) * 400) / u64::from(u16::MAX);
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(((base_ms * factor_milli) / 1000).max(100))
}

fn peer_info() -> ClientInfo {
    ClientInfo {
        kind: ClientKind::Cli,
        name: "viz-peer".into(),
    }
}
