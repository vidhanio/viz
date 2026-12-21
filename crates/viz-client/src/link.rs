//! Dialing one environment: the negotiated connection plus its initial
//! workspace snapshot, redialed with backoff whenever it drops.

use std::time::Duration;

use backon::{ExponentialBuilder, Retryable as _};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use viz_protocol::{Event, WorkspaceSnapshot, methods};
use viz_rpc::{Client, Endpoint};

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("cancelled")]
    Cancelled,
    #[error(transparent)]
    Rpc(#[from] viz_rpc::Error),
    #[error("event stream unavailable")]
    NoEvents,
}

#[derive(Debug)]
pub struct Link {
    pub client: Client,
    pub events: broadcast::Receiver<Event>,
    pub snapshot: WorkspaceSnapshot,
}

impl Link {
    async fn dial(endpoint: &Endpoint) -> Result<Self, ConnectError> {
        let client = Client::connect(endpoint).await?;
        let events = client.subscribe_events().ok_or(ConnectError::NoEvents)?;
        let snapshot = client.call(methods::WorkspaceSnapshot).await?;
        Ok(Self {
            client,
            events,
            snapshot,
        })
    }
}

#[derive(Debug)]
pub enum LinkEvent {
    Retrying { error: String, retry_in: Duration },
    Connected(Link),
    Disconnected { reason: String },
}

pub async fn run_connector(
    endpoint: Endpoint,
    reconnect: ExponentialBuilder,
    cancel: CancellationToken,
    links: mpsc::UnboundedSender<LinkEvent>,
    mut reconnect_wake: watch::Receiver<u64>,
) {
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let attempt = || async {
            tokio::select! {
                () = cancel.cancelled() => Err(ConnectError::Cancelled),
                result = Link::dial(&endpoint) => result,
            }
        };
        let notify_links = links.clone();
        let retry = attempt
            .retry(reconnect)
            .when(|error| !matches!(error, ConnectError::Cancelled))
            .notify(move |error, retry_in| {
                let _sent = notify_links.send(LinkEvent::Retrying {
                    error: error.to_string(),
                    retry_in,
                });
            });
        let result = tokio::select! {
            () = cancel.cancelled() => return,
            result = retry => result,
            changed = reconnect_wake.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        };
        let Ok(link) = result else { return };
        let client = link.client.clone();
        if links.send(LinkEvent::Connected(link)).is_err() {
            return;
        }
        tokio::select! {
            () = cancel.cancelled() => {
                client.close();
                return;
            }
            () = client.closed() => {
                let reason = client
                    .close_reason()
                    .map_or_else(|| "connection closed".into(), |reason| reason.to_string());
                let _sent = links.send(LinkEvent::Disconnected { reason });
            }
            changed = reconnect_wake.changed() => {
                if changed.is_err() {
                    client.close();
                    return;
                }
                client.close();
                let _sent = links.send(LinkEvent::Disconnected {
                    reason: "reconnect requested".into(),
                });
            }
        }
    }
}
