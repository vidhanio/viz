//! Owning authenticated control and links between environments.
//!
//! Each configured remote peer is owned by a single [`PeerLink`] background
//! actor tied to server shutdown. Callers observe its [`LinkState`] over a
//! `watch` channel and reuse the live connection. Failed dials
//! back off exponentially with jitter (`1s -> 2s -> 4s -> 8s -> 16s -> 30s`)
//! and transition to a terminal [`LinkState::Stalled`] state after sustained
//! failures or immediately on permanent SSH/auth/protocol/environment errors so
//! unreachable peers do not spin SSH processes indefinitely.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use tokio::{
    sync::{Notify, Semaphore, watch},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{HarnessRequestId, Method, ThreadId};
use viz_rpc::{Client, Endpoint, PeerIdentity};

use crate::{
    config::Config,
    error::Error,
    wire::{Environment, EnvironmentStatus},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const RPC_TIMEOUT: Duration = Duration::from_secs(8);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Concurrent requests to one peer, within its server's limit on a
/// connection's outstanding requests.
const MAX_PEER_CONCURRENCY: usize = 24;
const BACKOFF_BASE: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Backoff retries (`1s -> 2s -> 4s -> 8s -> 16s -> 30s`, ~61s total) before
/// entering [`LinkState::Stalled`].
const MAX_BACKOFF_RETRIES: u32 = 6;
/// Minimum elapsed time in [`LinkState::Stalled`] before a passive
/// `ListEnvironments` probe wakes the link for a fresh reconnect cycle.
const STALLED_PROBE_COOLDOWN: Duration = Duration::from_secs(60);

/// Lifecycle of a single remote peer's owning link.
#[derive(Debug, Clone)]
pub(crate) enum LinkState {
    Disconnected,
    Connecting,
    Connected(Client),
    Reconnecting,
    Stalled { error: String, since: Instant },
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
    permits: Semaphore,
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
                        permits: Semaphore::new(MAX_PEER_CONCURRENCY),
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

    /// Each remote peer's link state, to follow its transitions.
    pub(crate) fn links(&self) -> impl Iterator<Item = (&str, watch::Receiver<LinkState>)> {
        self.entries
            .iter()
            .map(|(id, peer)| (id.as_str(), peer.state.subscribe()))
    }

    pub(crate) fn reachable(&self, id: &str) -> bool {
        id == self.local
            || self
                .get(id)
                .is_some_and(|peer| peer.state.borrow().is_connected())
    }

    /// Explicitly wakes a remote peer link (e.g. for a new delegation or
    /// successful proxy connect), bypassing backoff and stall cooldowns.
    pub(crate) fn wake(&self, id: &str) {
        if let Some(peer) = self.get(id) {
            peer.wake.notify_one();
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
                | LinkState::Reconnecting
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

    /// Reads one chunk of a pending request's body from a remote environment.
    /// The peer's content plane enforces the same size bound as a local read.
    pub(crate) async fn request_chunk(
        &self,
        id: &str,
        thread: ThreadId,
        request: HarnessRequestId,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64), Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let client = Self::finish(id, peer.connect(true).await)?;
        let len = u32::try_from(len).map_err(Error::corrupt)?;
        client
            .get_request_chunk(thread, request, offset, len)
            .await
            .map_err(|error| Self::finish_error(id, error.into()))
    }

    /// Calls `params` on peer `id`, connecting its link if it is down, and
    /// allowing `extra_wait` beyond the usual timeout for a request that waits
    /// on purpose.
    pub(crate) async fn call<M: Method>(
        &self,
        id: &str,
        params: &M,
        extra_wait: Duration,
    ) -> Result<M::Response, Error> {
        let client = self
            .call_prepared(id, params, extra_wait, async { Ok(true) })
            .await?;
        Ok(client.expect("unconditional peer request"))
    }

    /// Persists dispatch intent after connecting and before sending the
    /// request.
    pub(crate) async fn call_prepared<M: Method>(
        &self,
        id: &str,
        params: &M,
        extra_wait: Duration,
        prepare: impl Future<Output = Result<bool, Error>> + Send,
    ) -> Result<Option<M::Response>, Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let client = Self::finish(id, peer.connect(true).await)?;
        if !prepare.await? {
            return Ok(None);
        }
        Self::finish(
            id,
            execute_rpc(&client, params, RPC_TIMEOUT + extra_wait).await,
        )
        .map(Some)
    }

    /// Stages a raw blob over the peer's link before a task claims it.
    pub(crate) async fn push_blob(&self, id: &str, sha: &str, bytes: Vec<u8>) -> Result<(), Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permits
            .acquire()
            .await
            .map_err(|error| Self::finish_error(id, error.into()))?;
        let reply = async {
            let client = peer.connect(false).await?;
            match timeout(
                UPLOAD_TIMEOUT,
                client.stage_blob(sha, "application/octet-stream", &bytes),
            )
            .await
            {
                Ok(result) => Ok::<_, PeerRpcError>(result?),
                Err(error) => Err(error.into()),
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

    fn require(&self, id: &str) -> Result<&Peer, Error> {
        self.get(id)
            .ok_or_else(|| Error::unavailable(format!("unknown environment {id}")))
    }

    fn finish<T>(id: &str, result: Result<T, PeerRpcError>) -> Result<T, Error> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => Err(Self::finish_error(id, error)),
        }
    }

    fn finish_error(id: &str, error: PeerRpcError) -> Error {
        if let PeerRpcError::Client(viz_rpc::Error::Rpc { code, message, .. }) = error {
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
            if matches!(error, viz_rpc::Error::Closed(_)) {
                client.close();
            }
            Err(error.into())
        }
        // The link stays up: other calls share it, and its heartbeat
        // notices a dead peer. The late reply is dropped.
        Err(elapsed) => Err(elapsed.into()),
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
    Client(#[from] viz_rpc::Error),
}

impl Peer {
    async fn connect(&self, wake_if_needed: bool) -> Result<Client, PeerRpcError> {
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
                    LinkState::Reconnecting if connecting => {
                        return Err(PeerRpcError::Unavailable);
                    }
                    LinkState::Connecting => connecting = true,
                    LinkState::Disconnected | LinkState::Reconnecting | LinkState::Connected(_) => {
                    }
                }
            }
        })
        .await;
        match waited {
            Ok(result) => result,
            Err(elapsed) => Err(elapsed.into()),
        }
    }
}

/// Owning background actor for one remote peer's link.
struct PeerLink {
    local: String,
    id: String,
    endpoint: Endpoint,
    state: watch::Sender<LinkState>,
    wake: Arc<Notify>,
    probe: Arc<Notify>,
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
                delegation: true,
            };
            let dial = timeout(
                CONNECT_TIMEOUT,
                Client::connect_peer(&self.endpoint, &self.id, identity),
            );
            let connected = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                result = dial => result,
            };
            match connected {
                Ok(Ok(client)) => {
                    attempts = 0;
                    tracing::info!(peer = %self.id, "peer link connected");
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
                    tracing::warn!(peer = %self.id, "peer link closed");
                    immediate = self
                        .handle_transient_failure("connection closed", &mut attempts, &stop)
                        .await;
                }
                Ok(Err(error)) if error.is_permanent() => {
                    let message = viz_rpc::report(&error);
                    tracing::warn!(
                        peer = %self.id,
                        error = %message,
                        "peer link stalled on permanent error"
                    );
                    self.state.send_replace(LinkState::Stalled {
                        error: message,
                        since: Instant::now(),
                    });
                }
                Ok(Err(error)) => {
                    immediate = self
                        .handle_transient_failure(&viz_rpc::report(&error), &mut attempts, &stop)
                        .await;
                }
                Err(_) => {
                    immediate = self
                        .handle_transient_failure("connect timed out", &mut attempts, &stop)
                        .await;
                }
            }
        }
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
                        | LinkState::Reconnecting => false,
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
                "peer link stalled after sustained failures"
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
        self.state.send_replace(LinkState::Reconnecting);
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
