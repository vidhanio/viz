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
use futures_util::future::BoxFuture;
use serde_json::value::RawValue;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use viz_protocol::{EnvironmentList, HostId, ListEnvironments, Method, RPC_PATH, peer::PeerMethod};

use crate::{
    config::Config,
    environments::Peers,
    error::{Error, RequestError},
    rpc::{self, CallCtx, Handler, Principal, handlers},
    tasks::Tasks,
    wire::{Hello, HelloParams, Id, Request, encode},
    workspace::Workspace,
};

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
        host: Option<String>,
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
            host: host
                .and_then(|value| HostId::try_from(value).ok())
                .unwrap_or_else(|| HostId::from(uuid::Uuid::new_v4())),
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

    async fn call(
        &self,
        ctx: &CallCtx,
        method: &str,
        raw: &str,
        selected: Option<Route>,
    ) -> Result<Box<RawValue>, Error> {
        match selected {
            Some(Route::Service(call)) => call(self, ctx, raw).await,
            _ => Err(rpc::unknown(method)),
        }
    }
}

handlers! {
    Server {
        HelloParams, sync |server, params| {
            Ok(Hello {
                supported: viz_protocol::PROTOCOL_RANGE,
                protocol: viz_protocol::PROTOCOL_RANGE.negotiate(params.supported),
                version: VERSION.into(),
                environment: server.environment.clone(),
                host: server.host.clone(),
            })
        }
        ListEnvironments, sync |server, _| {
            Ok(EnvironmentList { environments: server.peers.list() })
        }
    }
}

type RpcResult<'a> = BoxFuture<'a, Result<Box<RawValue>, Error>>;
type ServiceCall<C> = for<'a> fn(&'a C, &'a CallCtx, &'a str) -> RpcResult<'a>;
type SessionCall<C> = for<'a> fn(&'a mut C, &'a CallCtx, &'a str) -> RpcResult<'a>;

type HandshakeCall =
    for<'a> fn(&'a Server, &'a CallCtx, HelloParams) -> BoxFuture<'a, Result<Hello, Error>>;

enum Route {
    Service(ServiceCall<Server>),
    Subscription(SessionCall<socket::Subscriptions>),
    Checkout(SessionCall<socket::CheckoutWatches>),
    Handshake(HandshakeCall),
}

async fn call_service<M: Method>(
    service: &impl Handler<M>,
    ctx: &CallCtx,
    raw: &str,
) -> Result<Box<RawValue>, Error> {
    encode(rpc::invoke::<M>(service, ctx, || rpc::parse(raw)).await?)
}

macro_rules! route_entry {
    (handshake, $method:ty) => {
        Route::Handshake(|server, ctx, input| {
            Box::pin(rpc::invoke::<$method>(server, ctx, || Ok(input)))
        })
    };
    (server, $method:ty) => {
        Route::Service(|server, ctx, raw| Box::pin(call_service::<$method>(server, ctx, raw)))
    };
    (workspace, $method:ty) => {
        Route::Service(|server, ctx, raw| {
            Box::pin(call_service::<$method>(&server.workspace, ctx, raw))
        })
    };
    (tasks, $method:ty) => {
        Route::Service(|server, ctx, raw| {
            Box::pin(call_service::<$method>(&server.tasks, ctx, raw))
        })
    };
    (peer, $method:ty) => {
        Route::Service(|server, ctx, raw| Box::pin(call_peer::<$method>(server, ctx, raw)))
    };
    (session, $method:ty) => {
        Route::Subscription(|state, ctx, raw| {
            Box::pin(rpc::session_call::<_, $method>(state, ctx, raw))
        })
    };
    (checkout, $method:ty) => {
        Route::Checkout(|state, ctx, raw| {
            Box::pin(rpc::session_call::<_, $method>(state, ctx, raw))
        })
    };
}

async fn call_peer<M: PeerMethod>(
    server: &Server,
    ctx: &CallCtx,
    raw: &str,
) -> Result<Box<RawValue>, Error>
where
    Server: Handler<M>,
{
    let result = rpc::invoke::<M>(server, ctx, || {
        let input = rpc::parse(raw)?;
        peer_rpc::verify_source(ctx, &input)?;
        Ok(input)
    })
    .await?;
    encode(result)
}

macro_rules! routes {
    ($($lane:ident $params:ty => $name:literal, $response:ty, $scope:expr $(, $revision:ident)?;)*) => {
        fn route(method: &str) -> Option<Route> {
            match method {
                $($name => Some(route_entry!($lane, $params)),)*
                _ => None,
            }
        }
    };
}

viz_protocol::with_methods!(routes);

async fn upgrade(
    State(server): State<Arc<Server>>,
    Extension(principal): Extension<Principal>,
    Extension(PeerRpc(delegation)): Extension<PeerRpc>,
    ws: WebSocketUpgrade,
) -> HttpResponse {
    ws.max_message_size(viz_protocol::limits::MAX_WS_FRAME)
        .max_frame_size(viz_protocol::limits::MAX_WS_FRAME)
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
