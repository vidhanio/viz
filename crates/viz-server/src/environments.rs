//! Persistent authenticated control and content links between environments.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use tokio::{
    sync::{Mutex, Semaphore},
    time::timeout,
};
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
const MAX_PEER_CONCURRENCY: usize = 8;

#[derive(Debug)]
pub(crate) struct Peer {
    pub(crate) endpoint: Endpoint,
    control: Mutex<Option<Client>>,
    content: Mutex<Option<ContentClient>>,
    reachable: AtomicBool,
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
                (
                    id.clone(),
                    Peer {
                        endpoint: endpoint.clone(),
                        control: Mutex::new(None),
                        content: Mutex::new(None),
                        reachable: AtomicBool::new(false),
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

    pub(crate) fn get(&self, id: &str) -> Option<&Peer> {
        self.entries.get(id)
    }

    pub(crate) fn reachable(&self, id: &str) -> bool {
        id == self.local
            || self
                .get(id)
                .is_some_and(|peer| peer.reachable.load(Ordering::Relaxed))
    }

    pub(crate) fn mark(&self, id: &str, reachable: bool) {
        if let Some(peer) = self.get(id) {
            peer.mark(reachable);
        }
    }

    pub(crate) async fn list(&self) -> Vec<Environment> {
        let mut list = Vec::with_capacity(self.entries.len() + 1);
        list.push(Environment {
            id: self.local.clone(),
            url: None,
            status: EnvironmentStatus::Local,
        });
        list.extend(
            futures_util::future::join_all(self.entries.iter().map(|(id, peer)| async {
                let reachable = peer.control(self.identity(id)).await.is_ok();
                peer.mark(reachable);
                Environment {
                    id: id.clone(),
                    url: Some(peer.endpoint.to_string()),
                    status: if reachable {
                        EnvironmentStatus::Reachable
                    } else {
                        EnvironmentStatus::Unreachable
                    },
                }
            }))
            .await,
        );
        list
    }

    pub(crate) async fn call<M: Method>(
        &self,
        id: &str,
        params: &M,
        extra_wait: Duration,
    ) -> Result<M::Response, Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permit()
            .await
            .map_err(|error| self.finish_error(id, error))?;
        let reply = async {
            let client = peer.control(self.identity(id)).await?;
            Ok::<_, PeerRpcError>(timeout(RPC_TIMEOUT + extra_wait, client.request(params)).await??)
        }
        .await;
        self.finish(id, reply)
    }

    /// Stages a raw blob over the peer's content link before a task claims it.
    pub(crate) async fn push_blob(&self, id: &str, sha: &str, bytes: Vec<u8>) -> Result<(), Error> {
        let peer = self.require(id)?;
        let _permit = peer
            .permit()
            .await
            .map_err(|error| self.finish_error(id, error))?;
        let reply = async {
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
        let uploaded = self.finish(id, reply)?;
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

    fn identity<'a>(&'a self, destination: &'a str) -> PeerIdentity<'a> {
        PeerIdentity {
            source: &self.local,
            destination,
            delegation: true,
        }
    }

    fn finish<T>(&self, id: &str, result: Result<T, PeerRpcError>) -> Result<T, Error> {
        match result {
            Ok(value) => {
                self.mark(id, true);
                Ok(value)
            }
            Err(error) => Err(self.finish_error(id, error)),
        }
    }

    fn finish_error(&self, id: &str, error: PeerRpcError) -> Error {
        if let PeerRpcError::Client(viz_client::Error::Rpc { code, message, .. }) = error {
            self.mark(id, true);
            crate::wire::peer_error(code, &message)
        } else {
            self.mark(id, false);
            Error::PeerTransport {
                environment: id.to_owned(),
                source: error,
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PeerRpcError {
    #[error("peer concurrency closed")]
    Closed(#[from] tokio::sync::AcquireError),
    #[error("peer request timed out")]
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error(transparent)]
    Client(#[from] viz_client::Error),
}

impl Peer {
    async fn permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, PeerRpcError> {
        Ok(self.permits.acquire().await?)
    }

    async fn control(&self, identity: PeerIdentity<'_>) -> Result<Client, PeerRpcError> {
        let mut link = self.control.lock().await;
        if let Some(client) = link.as_ref().filter(|client| !client.is_closed()) {
            return Ok(client.clone());
        }
        let client = timeout(
            CONNECT_TIMEOUT,
            Client::connect_peer(&self.endpoint, peer_info(), identity),
        )
        .await??;
        *link = Some(client.clone());
        drop(link);
        Ok(client)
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

    fn mark(&self, reachable: bool) {
        self.reachable.store(reachable, Ordering::Relaxed);
    }
}

fn peer_info() -> ClientInfo {
    ClientInfo {
        kind: ClientKind::Cli,
        name: "viz-peer".into(),
    }
}
