//! The Unix-socket server: hello handshake, local sessions, and peer proxying.

mod socket;

use std::{future::Future, sync::Arc, time::Duration};

use serde::Serialize;
use serde_json::value::RawValue;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UnixStream,
    sync::{Semaphore, mpsc},
};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AttachmentContent, Base64Bytes, EntryContent, FileBytes, HELLO, Hello, HelloError,
    HelloRequest, HostId, ListEnvironments, Method, PROTOCOL_VERSION, PeerHello, ReadAttachment,
    ReadEntry, ReadFileBytes, ReadRequestBody, RequestBody, StageBlob, limits,
    rpc::{ErrorCode, Id, IncomingRequest, RpcError},
};
use viz_rpc::PeerIdentity;

use crate::{
    config::{self, Config},
    daemon::BoundListener,
    delegations::Delegations,
    environments::Peers,
    error::{Error, RequestError},
    rpc::{self, CallCtx, Handler, Principal, handlers},
    wire::{encode, encode_reply, raw_params, rpc_error},
    workspace::Workspace,
};

type Result<T, E = SessionError> = std::result::Result<T, E>;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole-value transfers allowed in flight across every connection.
const MAX_BULK_REQUESTS: usize = 2;

/// Why one client connection ended.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Workspace(#[from] Error),
    #[error("the session writer stopped")]
    Closed,
}

impl<T> From<mpsc::error::SendError<T>> for SessionError {
    fn from(_: mpsc::error::SendError<T>) -> Self {
        Self::Closed
    }
}

pub(crate) struct Server {
    workspace: Arc<Workspace>,
    peers: Arc<Peers>,
    delegations: Arc<Delegations>,
    environment: String,
    host: HostId,
    /// Bounds memory held by concurrent whole-value transfers.
    bulk: Arc<Semaphore>,
    stop: CancellationToken,
}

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
            bulk: Arc::new(Semaphore::new(MAX_BULK_REQUESTS)),
            stop,
        }
    }

    pub(crate) async fn run(
        self: &Arc<Self>,
        config: &Config,
        unix: BoundListener,
    ) -> std::result::Result<(), crate::Failure> {
        tracing::info!(
            environment = %self.environment,
            socket = %config.socket.display(),
            "viz listening"
        );
        crate::daemon::ready(&format!("Listening on unix://{}", config.socket.display()))?;
        loop {
            let stream = tokio::select! {
                () = self.stop.cancelled() => return Ok(()),
                accepted = unix.accept() => accepted.map_err(crate::Failure::Serve)?,
            };
            let server = Arc::clone(self);
            tokio::spawn(async move {
                if let Err(error) = server.connection(stream).await {
                    tracing::debug!(
                        error = &error as &dyn std::error::Error,
                        "client disconnected"
                    );
                }
            });
        }
    }

    /// Reads one hello line, answers it, and hands the connection to either a
    /// local session or a peer proxy.
    async fn connection(self: &Arc<Self>, stream: UnixStream) -> Result<()> {
        let mut lines = viz_rpc::Lines::new(stream);
        let Some((id, hello)) = read_hello(&mut lines).await? else {
            return Ok(());
        };
        if hello.protocol != PROTOCOL_VERSION {
            refuse(
                &mut lines,
                id,
                ErrorCode::INVALID_PARAMS,
                format!("this server speaks protocol {PROTOCOL_VERSION}"),
                Some(HelloError::Protocol {
                    server: PROTOCOL_VERSION,
                }),
            )
            .await?;
            return Ok(());
        }
        match hello
            .environment
            .as_deref()
            .filter(|environment| *environment != self.environment)
        {
            None => self.local(lines, hello.peer, id).await,
            Some(target) => {
                if hello.peer.is_some() {
                    refuse(
                        &mut lines,
                        id,
                        ErrorCode::NOT_FOUND,
                        format!("this is environment {}, not {target}", self.environment),
                        Some(HelloError::UnknownEnvironment {
                            expected: target.to_owned(),
                            actual: self.environment.clone(),
                        }),
                    )
                    .await?;
                    return Ok(());
                }
                self.proxy(lines, target.to_owned(), id).await
            }
        }
    }

    async fn local(
        self: &Arc<Self>,
        mut lines: viz_rpc::Lines<UnixStream>,
        peer: Option<PeerHello>,
        id: Id<'static>,
    ) -> Result<()> {
        let ctx = match peer {
            None => CallCtx::operator(Principal::Local),
            Some(PeerHello { source, delegation })
                if config::valid_name(&source) && source != self.environment =>
            {
                let principal = Principal::Peer(Arc::from(source));
                if delegation {
                    CallCtx::peer(principal)
                } else {
                    CallCtx::operator(principal)
                }
            }
            Some(_) => {
                let error = Error::invalid("invalid peer identity");
                reply::<Hello, _>(&mut lines, id, Err(error)).await?;
                return Ok(());
            }
        };
        reply::<Hello, _>(&mut lines, id.clone(), Ok(self.hello())).await?;
        let stream = lines.into_inner();
        socket::local_session(stream, Arc::clone(self), ctx).await
    }

    async fn proxy(
        self: &Arc<Self>,
        mut lines: viz_rpc::Lines<UnixStream>,
        target: String,
        id: Id<'static>,
    ) -> Result<()> {
        let Some(peer) = self.peers.get(&target) else {
            refuse(
                &mut lines,
                id,
                ErrorCode::NOT_FOUND,
                format!("unknown environment {target}"),
                Some(HelloError::UnknownEnvironment {
                    expected: target,
                    actual: self.environment.clone(),
                }),
            )
            .await?;
            return Ok(());
        };
        let endpoint = peer.endpoint.clone();
        let hello = PeerIdentity {
            source: &self.environment,
            delegation: false,
        }
        .hello(None);
        let (peer, hello) = match tokio::select! {
            () = self.stop.cancelled() => {
                let error = Error::unavailable("the server is stopping");
                reply::<Hello, _>(&mut lines, id, Err(error)).await?;
                return Ok(());
            }
            result = viz_rpc::dial_peer(&endpoint, &hello) => result,
        } {
            Ok(connected) => connected,
            Err(error) => {
                let failure = dial_failure(&error, &target);
                refuse(&mut lines, id, failure.code, failure.message, failure.data).await?;
                return Ok(());
            }
        };
        if !self
            .check_proxy_target(&mut lines, &id, &target, &hello)
            .await?
        {
            return Ok(());
        }
        reply::<Hello, _>(&mut lines, id, Ok(hello)).await?;
        if !self.peers.reachable(&target) {
            self.peers.wake(&target);
        }
        let mut client = lines.into_inner();
        let mut peer = peer;
        tokio::select! {
            () = self.stop.cancelled() => {}
            result = tokio::io::copy_bidirectional(&mut client, &mut peer) => { result?; }
        }
        Ok(())
    }

    /// Refuses a peer that answers for another environment.
    async fn check_proxy_target(
        &self,
        lines: &mut viz_rpc::Lines<UnixStream>,
        id: &Id<'static>,
        target: &str,
        hello: &Hello,
    ) -> Result<bool> {
        if hello.environment == target {
            return Ok(true);
        }
        refuse(
            lines,
            id.clone(),
            ErrorCode::NOT_FOUND,
            format!("this is environment {}, not {target}", hello.environment),
            Some(HelloError::UnknownEnvironment {
                expected: target.to_owned(),
                actual: hello.environment.clone(),
            }),
        )
        .await?;
        Ok(false)
    }

    fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            version: VERSION.into(),
            environment: self.environment.clone(),
            host: self.host.clone(),
        }
    }

    async fn read_request_body(
        &self,
        thread: viz_protocol::ThreadId,
        request: viz_protocol::HarnessRequestId,
        max_bytes: u64,
    ) -> std::result::Result<RequestBody, Error> {
        let limit = bounded(limits::REQUEST_BODY_BYTES, max_bytes);
        if let Some((bytes, total)) = self
            .workspace
            .read_request_body(thread, request, limit)
            .await?
        {
            whole("request body", total, limit)?;
            return serde_json::from_slice(&bytes).map_err(Error::corrupt);
        }
        let environment = self
            .workspace
            .child_environment(thread)
            .await?
            .ok_or_else(|| Error::not_found(format!("no request {request} in thread {thread}")))?;
        if environment == self.environment {
            return Err(Error::not_found(format!(
                "no request {request} in thread {thread}"
            )));
        }
        self.peers
            .call(
                &environment,
                &ReadRequestBody {
                    thread,
                    request,
                    max_bytes: max_bytes.min(limits::REQUEST_BODY_BYTES as u64),
                },
                Duration::ZERO,
            )
            .await
    }
}

/// The hello error a gateway returns when dialing a peer fails.
struct DialFailure {
    code: ErrorCode,
    message: String,
    data: Option<HelloError>,
}

fn dial_failure(error: &viz_rpc::Error, target: &str) -> DialFailure {
    match error {
        viz_rpc::Error::Protocol { server } => DialFailure {
            code: ErrorCode::INVALID_PARAMS,
            message: format!("environment {target} speaks protocol {server}"),
            data: Some(HelloError::Protocol { server: *server }),
        },
        viz_rpc::Error::Environment { actual, .. } => DialFailure {
            code: ErrorCode::NOT_FOUND,
            message: format!("this is environment {actual}, not {target}"),
            data: Some(HelloError::UnknownEnvironment {
                expected: target.to_owned(),
                actual: actual.clone(),
            }),
        },
        viz_rpc::Error::Ssh {
            message,
            permanent: true,
        } => DialFailure {
            code: ErrorCode::UNAVAILABLE,
            message: message.clone(),
            data: Some(HelloError::Ssh {
                message: message.clone(),
            }),
        },
        error @ (viz_rpc::Error::Connect { .. }
        | viz_rpc::Error::Ssh {
            permanent: false, ..
        }
        | viz_rpc::Error::Rpc { .. }
        | viz_rpc::Error::Encode { .. }
        | viz_rpc::Error::Decode { .. }
        | viz_rpc::Error::WriteContent(_)
        | viz_rpc::Error::Closed(_)) => DialFailure {
            code: ErrorCode::UNAVAILABLE,
            message: viz_rpc::report(error),
            data: None,
        },
    }
}

/// Reads the first line as a hello, writing a refusal when it is not one.
///
/// A closed stream or a client that missed the hello deadline is not waiting
/// for a reply, so both return `None` without writing.
async fn read_hello(
    lines: &mut viz_rpc::Lines<UnixStream>,
) -> Result<Option<(Id<'static>, HelloRequest)>> {
    let line = match tokio::time::timeout(HELLO_TIMEOUT, lines.next()).await {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) | Err(_) => return Ok(None),
        Ok(Err(error)) => return Err(error.into()),
    };
    let request = match parse_request(line.as_bytes()) {
        Ok(request) => request,
        Err(error) => {
            let error = Error::from(error);
            reply::<Hello, _>(lines, Id::Null, Err(error)).await?;
            return Ok(None);
        }
    };
    let id = request.id.clone().into_owned();
    if request.method != HELLO {
        let error = Error::invalid("expected a hello request");
        reply::<Hello, _>(lines, id, Err(error)).await?;
        return Ok(None);
    }
    match rpc::parse::<HelloRequest>(raw_params(&request)) {
        Ok(hello) => Ok(Some((id, hello))),
        Err(error) => {
            reply::<Hello, _>(lines, id, Err(error)).await?;
            Ok(None)
        }
    }
}

async fn reply<T: Serialize, R: AsyncRead + AsyncWrite + Unpin>(
    lines: &mut viz_rpc::Lines<R>,
    id: Id<'_>,
    result: std::result::Result<T, Error>,
) -> Result<()> {
    let line = encode_reply(id, result.map_err(|error| rpc_error(&error)))?;
    lines.write(&line).await?;
    Ok(())
}

async fn write_error<R: AsyncRead + AsyncWrite + Unpin>(
    lines: &mut viz_rpc::Lines<R>,
    id: Id<'_>,
    error: RpcError,
) -> Result<()> {
    let line = encode_reply::<Hello>(id, Err(error))?;
    lines.write(&line).await?;
    Ok(())
}

async fn refuse<R: AsyncRead + AsyncWrite + Unpin>(
    lines: &mut viz_rpc::Lines<R>,
    id: Id<'_>,
    code: ErrorCode,
    message: String,
    data: Option<HelloError>,
) -> Result<()> {
    write_error(
        lines,
        id,
        RpcError {
            code,
            message,
            data: data.and_then(|reason| serde_json::to_value(reason).ok()),
        },
    )
    .await
}

fn parse_request(data: &[u8]) -> std::result::Result<IncomingRequest<'_>, RequestError> {
    let request: IncomingRequest<'_> = serde_json::from_slice(data).map_err(|error| {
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

handlers! {
    Server {
        ListEnvironments, sync |server, _| {
            Ok(viz_protocol::EnvironmentList { environments: server.peers.list() })
        }
        ReadAttachment, |server, _ctx, ReadAttachment { thread, attachment, variant, max_bytes }| {
            let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, max_bytes);
            let (bytes, total, mime) = server
                .workspace
                .read_attachment(thread, &attachment, variant, limit)
                .await?;
            whole("attachment", total, limit)?;
            Ok(AttachmentContent { mime, data: Base64Bytes(bytes) })
        }
        ReadFileBytes, |server, _ctx, ReadFileBytes { root, path, variant, max_bytes }| {
            let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, max_bytes);
            let (bytes, total, mime) = server
                .workspace
                .read_file(root, &path, variant, limit)
                .await?;
            whole("file", total, limit)?;
            Ok(FileBytes { mime, data: Base64Bytes(bytes) })
        }
        ReadEntry, |server, _ctx, ReadEntry { thread, entry, max_bytes }| {
            let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, max_bytes);
            let (bytes, total, revision) = server
                .workspace
                .read_entry(thread, entry, limit)
                .await?;
            whole("entry", total, limit)?;
            Ok(EntryContent { revision, data: Base64Bytes(bytes) })
        }
        ReadRequestBody, |server, _ctx, ReadRequestBody { thread, request, max_bytes }| {
            server.read_request_body(thread, request, max_bytes).await
        }
        StageBlob, |server, ctx, StageBlob { name, mime, data }| {
            whole("blob", data.0.len() as u64, limits::ATTACHMENT_TOTAL_BYTES)?;
            server
                .workspace
                .stage_blob(&ctx.principal.key(), name, mime, data.0)
                .await
        }
    }
}

fn bounded(hard: usize, requested: u64) -> usize {
    usize::try_from(requested).unwrap_or(usize::MAX).min(hard)
}

fn whole(what: &str, total: u64, limit: usize) -> std::result::Result<(), Error> {
    if total > limit as u64 {
        return Err(Error::invalid(format!(
            "{what} too large to transfer ({} MiB > {} MiB)",
            total.div_ceil(limits::MIB as u64),
            (limit as u64).div_ceil(limits::MIB as u64)
        )));
    }
    Ok(())
}

type RpcResult<'a> =
    std::pin::Pin<Box<dyn Future<Output = std::result::Result<Box<RawValue>, Error>> + Send + 'a>>;
type ServiceCall<C> = for<'a> fn(&'a C, &'a CallCtx, &'a str) -> RpcResult<'a>;
type SessionCall<C> = for<'a> fn(&'a mut C, &'a CallCtx, &'a str) -> RpcResult<'a>;

#[derive(Clone, Copy)]
enum Route {
    Service(ServiceCall<Server>),
    Subscription(SessionCall<socket::Subscriptions>),
    Checkout(SessionCall<socket::CheckoutWatches>),
}

async fn call_service<M: Method>(
    service: &impl Handler<M>,
    ctx: &CallCtx,
    raw: &str,
) -> std::result::Result<Box<RawValue>, Error> {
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
