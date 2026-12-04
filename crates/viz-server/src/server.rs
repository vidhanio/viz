//! Peer calls and incremental WebSocket sessions over private Unix sockets.

mod content;
mod session;
mod socket;

use std::sync::Arc;

use axum::{
    Extension, Router,
    extract::{Request as HttpRequest, State, WebSocketUpgrade},
    http::{HeaderMap, HeaderValue, StatusCode, header::ORIGIN},
    middleware::{self, Next},
    response::{IntoResponse, Response as HttpResponse},
    routing::get,
};
use futures_util::future::BoxFuture;
use serde_json::value::RawValue;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    EnvironmentList, Hello, HostId, ListEnvironments, Method, PROTOCOL_VERSION, RPC_PATH, upgrade,
};

use crate::{
    config::Config,
    delegations::Delegations,
    environments::Peers,
    error::{Error, RequestError},
    rpc::{self, CallCtx, Handler, Principal, handlers},
    wire::{Id, Request, encode},
    workspace::Workspace,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct Server {
    workspace: Arc<Workspace>,
    peers: Arc<Peers>,
    delegations: Arc<Delegations>,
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
    let principal = match headers.get(upgrade::PEER) {
        Some(value) => match value.to_str() {
            Ok(id) if crate::config::valid_name(id) && id != server.environment => {
                Principal::Peer(Arc::from(id))
            }
            _ => return (StatusCode::BAD_REQUEST, "invalid peer identity").into_response(),
        },
        None => Principal::Local,
    };
    let delegation = headers.contains_key(upgrade::PEER_RPC);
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
        delegations: Arc<Delegations>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            workspace,
            peers,
            delegations,
            environment: config.environment.clone(),
            host: host
                .and_then(|value| HostId::try_from(value).ok())
                .unwrap_or_else(|| HostId::from(uuid::Uuid::new_v4())),
            stop,
        }
    }

    pub(crate) async fn run(
        self: &Arc<Self>,
        config: &Config,
        unix: UnixListener,
    ) -> Result<(), crate::Failure> {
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
            .map_err(crate::Failure::Serve)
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

impl Server {
    /// This environment, as a `101` describes it.
    fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            version: VERSION.into(),
            environment: self.environment.clone(),
            host: self.host.clone(),
        }
    }
}

handlers! {
    Server {
        ListEnvironments, sync |server, _| {
            Ok(EnvironmentList { environments: server.peers.list() })
        }
    }
}

type RpcResult<'a> = BoxFuture<'a, Result<Box<RawValue>, Error>>;
type ServiceCall<C> = for<'a> fn(&'a C, &'a CallCtx, &'a str) -> RpcResult<'a>;
type SessionCall<C> = for<'a> fn(&'a mut C, &'a CallCtx, &'a str) -> RpcResult<'a>;

enum Route {
    Service(ServiceCall<Server>),
    Subscription(SessionCall<socket::Subscriptions>),
    Checkout(SessionCall<socket::CheckoutWatches>),
}

async fn call_service<M: Method>(
    service: &impl Handler<M>,
    ctx: &CallCtx,
    raw: &str,
) -> Result<Box<RawValue>, Error> {
    encode(rpc::invoke::<M>(service, ctx, || rpc::parse(raw)).await?)
}

macro_rules! route_entry {
    (server, $method:ty) => {
        Route::Service(|server, ctx, raw| Box::pin(call_service::<$method>(server, ctx, raw)))
    };
    (workspace, $method:ty) => {
        Route::Service(|server, ctx, raw| {
            Box::pin(call_service::<$method>(&server.workspace, ctx, raw))
        })
    };
    (delegations, $method:ty) => {
        Route::Service(|server, ctx, raw| {
            Box::pin(call_service::<$method>(&server.delegations, ctx, raw))
        })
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

/// The upgrade is the whole handshake: it checks the protocol, picks this
/// environment or a peer to proxy to, and answers with the serving
/// environment's identity, so the socket carries only RPC traffic.
async fn upgrade(
    State(server): State<Arc<Server>>,
    Extension(principal): Extension<Principal>,
    Extension(PeerRpc(delegation)): Extension<PeerRpc>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> HttpResponse {
    let ws = ws
        .max_message_size(viz_protocol::limits::MAX_WS_FRAME)
        .max_frame_size(viz_protocol::limits::MAX_WS_FRAME);
    let protocol = headers
        .get(upgrade::PROTOCOL)
        .and_then(|value| value.to_str().ok()?.parse::<u32>().ok());
    if protocol != Some(PROTOCOL_VERSION) {
        return refuse(
            StatusCode::BAD_REQUEST,
            &[(upgrade::PROTOCOL, PROTOCOL_VERSION.to_string())],
            format!("this server speaks protocol {PROTOCOL_VERSION}"),
        );
    }
    let target = match headers.get(upgrade::ENVIRONMENT).map(HeaderValue::to_str) {
        None => None,
        Some(Ok(id)) if id == server.environment => None,
        Some(Ok(id)) => Some(id.to_owned()),
        Some(Err(_)) => {
            return refuse(StatusCode::BAD_REQUEST, &[], "invalid environment".into());
        }
    };
    if let Some(target) = target {
        // A peer reaches only this environment; only a user is proxied.
        if matches!(principal, Principal::Peer(_)) {
            return refuse(
                StatusCode::BAD_REQUEST,
                &[(upgrade::ENVIRONMENT, server.environment.clone())],
                format!("this is environment {}, not {target}", server.environment),
            );
        }
        return socket::proxy(server, ws, target, principal).await;
    }
    let hello = server.hello();
    let ctx = if delegation {
        CallCtx::peer(principal)
    } else {
        CallCtx::operator(principal)
    };
    let response = ws.on_upgrade(move |socket| async move {
        if let Err(error) = socket::local_session(socket, server, ctx).await {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "client disconnected"
            );
        }
    });
    with_hello(response, &hello)
}

/// Describes the serving environment on a `101`.
fn with_hello(mut response: HttpResponse, hello: &Hello) -> HttpResponse {
    let headers = response.headers_mut();
    for (name, value) in [
        (upgrade::PROTOCOL, hello.protocol.to_string()),
        (upgrade::VERSION, hello.version.clone()),
        (upgrade::ENVIRONMENT, hello.environment.clone()),
        (upgrade::HOST, hello.host.to_string()),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    }
    response
}

/// Refuses an upgrade: `4xx` when retrying cannot help, `5xx` when it may.
fn refuse(status: StatusCode, headers: &[(&'static str, String)], reason: String) -> HttpResponse {
    let mut response = (status, reason).into_response();
    for (name, value) in headers {
        if let Ok(value) = HeaderValue::from_str(value) {
            response.headers_mut().insert(*name, value);
        }
    }
    response
}

fn parse_request(data: &[u8]) -> Result<Request<'_>, RequestError> {
    let request: Request<'_> = serde_json::from_slice(data).map_err(|error| {
        if error.is_syntax() || error.is_eof() {
            RequestError::Malformed(error)
        } else {
            RequestError::NotARequest(error)
        }
    })?;
    if request.id == Id::Null {
        return Err(RequestError::NoId);
    }
    Ok(request)
}
