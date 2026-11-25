//! Authenticated peer calls and incremental WebSocket sessions over
//! local Unix domain sockets and optional authenticated TCP listeners.

mod content;
mod peer_rpc;
mod socket;

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    Extension, Json, Router,
    extract::{Request as HttpRequest, State, WebSocketUpgrade},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, ORIGIN},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response as HttpResponse},
    routing::get,
};
use serde_json::{json, value::RawValue};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, UnixListener};
use tokio_util::sync::CancellationToken;
use viz_config::{ExposeSecret as _, SecretString};
use viz_protocol::{EnvironmentList, HostId, ListEnvironments};

use crate::{
    config::Config,
    environments::Peers,
    error::{Error, RequestError},
    rpc::{self, CallCtx, Principal, Route, handlers},
    tasks::{self, Tasks},
    wire::{HEALTH_PATH, Hello, HelloParams, Id, PROTOCOL_VERSION, RPC_PATH, Request},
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

#[derive(Clone)]
struct TcpAuth {
    client_token: Option<Arc<SecretString>>,
    peer_tokens: Arc<[(Arc<str>, Arc<SecretString>)]>,
}

impl TcpAuth {
    fn from_config(config: &Config) -> Self {
        let peer_tokens = config
            .environments
            .iter()
            .filter_map(|(id, peer)| {
                peer.accept
                    .as_ref()
                    .map(|token| (Arc::<str>::from(id.as_str()), Arc::clone(token)))
            })
            .collect();
        Self {
            client_token: config.token.clone(),
            peer_tokens,
        }
    }

    /// Evaluates every configured credential in constant time without
    /// short-circuiting so token comparisons do not leak slot order.
    fn authenticate(&self, headers: &HeaderMap) -> Option<Principal> {
        let given = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))?
            .as_bytes();
        let mut matched = self
            .client_token
            .as_ref()
            .filter(|token| bool::from(given.ct_eq(token.expose_secret().as_bytes())))
            .map(|_| Principal::Client);
        for (env_id, token) in self.peer_tokens.iter() {
            if bool::from(given.ct_eq(token.expose_secret().as_bytes())) {
                matched = Some(Principal::Peer(Arc::clone(env_id)));
            }
        }
        matched
    }
}

#[derive(Clone)]
enum Transport {
    Unix,
    Tcp(TcpAuth),
}

#[derive(Clone)]
struct Listener {
    server: Arc<Server>,
    transport: Transport,
}

impl Listener {
    fn router(self) -> Router {
        let guard_state = self.clone();
        Router::new()
            .route(HEALTH_PATH, get(health))
            .route(RPC_PATH, get(upgrade))
            .layer(middleware::from_fn_with_state(guard_state, guard))
            .with_state(self)
    }
}

async fn guard(
    State(listener): State<Listener>,
    mut request: HttpRequest,
    next: Next,
) -> HttpResponse {
    let headers = request.headers();
    if headers.contains_key(ORIGIN) {
        return (StatusCode::FORBIDDEN, "browser origin rejected").into_response();
    }
    if headers
        .get("x-viz-environment")
        .is_some_and(|value| value.as_bytes() != listener.server.environment.as_bytes())
    {
        return (StatusCode::BAD_REQUEST, "environment identity mismatch").into_response();
    }
    let principal = match &listener.transport {
        Transport::Unix => match headers.get("x-viz-peer") {
            Some(value) => match value.to_str() {
                Ok(id) if crate::config::valid_name(id) && id != listener.server.environment => {
                    Principal::Peer(Arc::from(id))
                }
                _ => return (StatusCode::BAD_REQUEST, "invalid peer identity").into_response(),
            },
            None => Principal::Local,
        },
        Transport::Tcp(auth) => match auth.authenticate(headers) {
            Some(principal) => principal,
            None => return StatusCode::UNAUTHORIZED.into_response(),
        },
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

    pub(crate) async fn run(
        self: &Arc<Self>,
        config: &Config,
        unix: UnixListener,
        tcp: Option<TcpListener>,
    ) -> Result<()> {
        let unix_state = Listener {
            server: Arc::clone(self),
            transport: Transport::Unix,
        };
        let status = if let Some(tcp_listener) = &tcp {
            let addr = tcp_listener.local_addr()?;
            tracing::info!(
                environment = %self.environment,
                socket = %config.socket.display(),
                address = %addr,
                "viz listening"
            );
            format!("Listening on unix://{} and {addr}", config.socket.display())
        } else {
            tracing::info!(
                environment = %self.environment,
                socket = %config.socket.display(),
                "viz listening"
            );
            format!("Listening on unix://{}", config.socket.display())
        };
        crate::daemon::ready(&status)?;
        let serve_unix = async {
            axum::serve(unix, unix_state.router())
                .with_graceful_shutdown(self.stop.clone().cancelled_owned())
                .await
                .context("serving viz Unix RPC")
        };
        if let Some(tcp_listener) = tcp {
            let tcp_state = Listener {
                server: Arc::clone(self),
                transport: Transport::Tcp(TcpAuth::from_config(config)),
            };
            let serve_tcp = async {
                axum::serve(tcp_listener, tcp_state.router())
                    .with_graceful_shutdown(self.stop.clone().cancelled_owned())
                    .await
                    .context("serving viz TCP RPC")
            };
            tokio::try_join!(serve_unix, serve_tcp)?;
            Ok(())
        } else {
            serve_unix.await
        }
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

async fn health(
    State(listener): State<Listener>,
    Extension(_principal): Extension<Principal>,
) -> HttpResponse {
    Json(json!({
        "ok": true,
        "version": VERSION,
        "protocol": PROTOCOL_VERSION,
        "environment": listener.server.environment,
    }))
    .into_response()
}

async fn upgrade(
    State(listener): State<Listener>,
    Extension(principal): Extension<Principal>,
    Extension(PeerRpc(delegation)): Extension<PeerRpc>,
    ws: WebSocketUpgrade,
) -> HttpResponse {
    ws.max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .on_upgrade(move |socket| async move {
            if let Err(error) =
                socket::connect(socket, listener.server, principal, delegation).await
            {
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
