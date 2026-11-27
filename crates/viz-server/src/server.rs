//! Peer calls and incremental WebSocket sessions over private Unix sockets.

mod content;
mod peer_rpc;
mod session;
mod socket;

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    Extension, Router,
    extract::{Request as HttpRequest, State, WebSocketUpgrade},
    http::{StatusCode, header::ORIGIN},
    middleware::{self, Next},
    response::{IntoResponse, Response as HttpResponse},
    routing::get,
};
use serde_json::value::RawValue;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use viz_protocol::{EnvironmentList, HostId, ListEnvironments, RPC_PATH};

use crate::{
    config::Config,
    environments::Peers,
    error::{Error, RequestError},
    rpc::{self, CallCtx, Principal, Route, handlers},
    tasks::{self, Tasks},
    wire::{Hello, HelloParams, Id, PROTOCOL_VERSION, Request},
    workspace::{self, Workspace},
};

const MAX_FRAME: usize = viz_protocol::limits::MAX_WS_FRAME;
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct Server {
    workspace: Arc<Workspace>,
    peers: Arc<Peers>,
    tasks: Arc<Tasks>,
    environment: String,
    host: HostId,
    stop: CancellationToken,
}

async fn guard(
    State(server): State<Arc<Server>>,
    mut request: HttpRequest,
    next: Next,
) -> HttpResponse {
    let headers = request.headers();
    if headers.contains_key(ORIGIN) {
        return (StatusCode::FORBIDDEN, "browser origin rejected").into_response();
    }
    if headers
        .get("x-viz-environment")
        .is_some_and(|value| value.as_bytes() != server.environment.as_bytes())
    {
        return (StatusCode::BAD_REQUEST, "environment identity mismatch").into_response();
    }
    let principal = match headers.get("x-viz-peer") {
        Some(value) => match value.to_str() {
            Ok(id) if crate::config::valid_name(id) && id != server.environment => {
                Principal::Peer(Arc::from(id))
            }
            _ => return (StatusCode::BAD_REQUEST, "invalid peer identity").into_response(),
        },
        None => Principal::Local,
    };
    let delegation = headers.contains_key("x-viz-peer-rpc");
    if delegation && !matches!(principal, Principal::Peer(_)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    request.extensions_mut().insert(PeerRpc(delegation));
    request.extensions_mut().insert(principal);
    next.run(request).await
}

#[derive(Clone, Copy)]
struct PeerRpc(bool);

impl Server {
    pub(crate) fn new(
        config: &Config,
        workspace: Arc<Workspace>,
        peers: Arc<Peers>,
        tasks: Arc<Tasks>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            workspace,
            peers,
            tasks,
            environment: config.environment.clone(),
            host: HostId(
                viz_config::local_host_fingerprint()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            ),
            stop,
        }
    }

    pub(crate) async fn run(self: &Arc<Self>, config: &Config, unix: UnixListener) -> Result<()> {
        let router = Router::new()
            .route(RPC_PATH, get(upgrade))
            .layer(middleware::from_fn_with_state(Arc::clone(self), guard))
            .with_state(Arc::clone(self));
        tracing::info!(
            environment = %self.environment,
            socket = %config.socket.display(),
            "viz listening"
        );
        crate::daemon::ready(&format!("Listening on unix://{}", config.socket.display()))?;
        axum::serve(unix, router)
            .with_graceful_shutdown(self.stop.clone().cancelled_owned())
            .await
            .context("serving viz Unix RPC")
    }

    async fn call(&self, ctx: &CallCtx, method: &str, raw: &str) -> Result<Box<RawValue>, Error> {
        if let Some(route) = Route::find(ROUTES, method) {
            route.call(self, ctx, raw).await
        } else if let Some(route) = Route::find(tasks::ROUTES, method) {
            route.call(&self.tasks, ctx, raw).await
        } else if let Some(route) = Route::find(workspace::ROUTES, method) {
            route.call(&self.workspace, ctx, raw).await
        } else if let Some(route) = Route::find(peer_rpc::ROUTES, method) {
            route.call(self, ctx, raw).await
        } else {
            Err(rpc::unknown(method))
        }
    }

    fn hello(&self, params: &HelloParams) -> Result<Hello, Error> {
        if params.protocol != PROTOCOL_VERSION {
            return Err(Error::invalid(format!(
                "expected protocol {PROTOCOL_VERSION}"
            )));
        }
        Ok(Hello {
            protocol: PROTOCOL_VERSION,
            version: VERSION.into(),
            environment: self.environment.clone(),
            host: self.host.clone(),
        })
    }
}

handlers! {
    ROUTES for Server {
        ListEnvironments, |server, _| {
            Ok(EnvironmentList { environments: server.peers.list().await })
        }
    }
}

async fn upgrade(
    State(server): State<Arc<Server>>,
    Extension(principal): Extension<Principal>,
    Extension(PeerRpc(delegation)): Extension<PeerRpc>,
    ws: WebSocketUpgrade,
) -> HttpResponse {
    ws.max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .on_upgrade(move |socket| async move {
            if let Err(error) = socket::connect(socket, server, principal, delegation).await {
                tracing::debug!(%error, "client disconnected");
            }
        })
}

fn parse_request(data: &[u8]) -> Result<Request<'_>, RequestError> {
    let request: Request<'_> = serde_json::from_slice(data).map_err(|error| {
        if error.is_syntax() || error.is_eof() {
            RequestError::Malformed(error.to_string())
        } else {
            RequestError::NotARequest(error.to_string())
        }
    })?;
    if request.id == Id::Null {
        return Err(RequestError::NotARequest(
            "expected a JSON-RPC 2.0 request with an ID".into(),
        ));
    }
    Ok(request)
}
