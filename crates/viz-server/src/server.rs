//! The Unix-socket server: hello handshake, local sessions, and peer proxying.

pub(crate) mod socket;

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{
    Caller, HELLO, Hello, HelloError, HelloRequest, HostId, PROTOCOL_VERSION, PeerHello,
    rpc::{ErrorCode, RequestFrame, RpcError, RpcErrorData},
};
use viz_rpc::PeerIdentity;

use crate::{
    config::{self, Config},
    daemon::BoundListener,
    delegations::Delegations,
    environments::{Peer, PeerRpcError, Peers, Stall},
    error::Error,
    rpc::{self, CallCtx, Principal},
    wire::{encode_value_reply, rpc_error},
    workspace::Workspace,
};

type Result<T, E = SessionError> = std::result::Result<T, E>;

/// A connection's byte stream: a Unix socket client, or a session on a
/// peer's link.
pub(crate) type Stream = Box<dyn viz_rpc::Io>;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why one client connection ended.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A frame that is not a request: the client speaks another protocol,
    /// and nothing it sends after can be read either.
    #[error("unreadable request frame")]
    Frame(#[source] postcard::Error),
    #[error("encoding a frame")]
    Encode(#[source] postcard::Error),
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

/// A connection being served.
type Serving = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// Where a connection arrived from.
enum Arrival {
    /// This server's Unix socket.
    Socket,
    /// A session on peer `source`'s link, which may only speak as that peer.
    Link(Arc<str>),
}

pub(crate) struct Server {
    pub(crate) workspace: Arc<Workspace>,
    pub(crate) peers: Arc<Peers>,
    pub(crate) delegations: Arc<Delegations>,
    pub(crate) environment: String,
    pub(crate) host: HostId,
    pub(crate) stop: CancellationToken,
}

enum Incoming {
    Unix(tokio::net::UnixStream),
    Tailnet(tokio::net::TcpStream, viz_config::SocketPath),
}

impl Incoming {
    async fn tailnet(
        listener: Option<&(tokio::net::TcpListener, viz_config::SocketPath)>,
    ) -> std::io::Result<Self> {
        let Some((listener, path)) = listener else {
            return std::future::pending().await;
        };
        let (stream, _) = listener.accept().await?;
        Ok(Self::Tailnet(stream, path.clone()))
    }

    async fn admit(self) -> Result<Stream, viz_rpc::Error> {
        match self {
            Self::Unix(stream) => Ok(Box::new(stream)),
            Self::Tailnet(stream, path) => {
                Ok(Box::new(viz_rpc::tailnet::accept(stream, &path).await?))
            }
        }
    }
}

impl Server {
    #[expect(
        clippy::too_many_arguments,
        reason = "constructing the server wires its independent owners once"
    )]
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
        unix: BoundListener,
    ) -> std::result::Result<(), crate::Failure> {
        let tailnet = if let Some(settings) = &config.tailnet {
            let listener = tokio::net::TcpListener::bind(settings.listen)
                .await
                .map_err(crate::Failure::Serve)?;
            tracing::info!(
                "tailnet listening on {}",
                listener.local_addr().map_err(crate::Failure::Serve)?
            );
            Some((listener, settings.localapi.clone()))
        } else {
            None
        };
        tracing::info!(
            environment = %self.environment,
            socket = %config.socket.as_path().display(),
            "viz listening"
        );
        crate::daemon::ready(&format!(
            "Listening on unix://{}",
            config.socket.as_path().display()
        ))?;
        let connections = TaskTracker::new();
        let outcome = loop {
            let accepted = tokio::select! {
                () = self.stop.cancelled() => break Ok(()),
                accepted = Incoming::tailnet(tailnet.as_ref()) => accepted,
                accepted = unix.accept() => accepted.map(Incoming::Unix),
            };
            let incoming = match accepted {
                Ok(incoming) => incoming,
                Err(error) => break Err(crate::Failure::Serve(error)),
            };
            let server = Arc::clone(self);
            connections.spawn(async move {
                let stream = tokio::select! {
                    () = server.stop.cancelled() => return,
                    result = incoming.admit() => match result {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::debug!(%error, "tailnet admission failed");
                            return;
                        }
                    },
                };
                if let Err(error) = server.connection(stream, Arrival::Socket).await {
                    tracing::debug!(
                        error = &error as &dyn std::error::Error,
                        "client disconnected"
                    );
                }
            });
        };
        // Connections only end once told to: stop them before waiting, or a
        // failed accept would wait on clients that never leave.
        self.stop.cancel();
        connections.close();
        connections.wait().await;
        outcome
    }

    /// Runs request work a connection awaits inline, unless the server starts
    /// shutting down first, so a slow call cannot hold up the shutdown drain.
    pub(crate) async fn unless_stopping<T>(
        &self,
        work: impl Future<Output = std::result::Result<T, Error>>,
    ) -> std::result::Result<T, Error> {
        tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(Error::unavailable("the server is shutting down")),
            result = work => result,
        }
    }

    /// Serves one connection. Boxed, because a connection may carry a link
    /// whose sessions are connections themselves.
    fn connection(self: Arc<Self>, stream: Stream, arrival: Arrival) -> Serving {
        Box::pin(async move { self.answer(stream, arrival).await })
    }

    /// Reads one hello frame, answers it, and hands the connection to a
    /// local session, a peer's link, or a peer proxy.
    async fn answer(self: &Arc<Self>, stream: Stream, arrival: Arrival) -> Result<()> {
        let mut frames = viz_rpc::Frames::new(stream);
        let next = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(()),
            timed = tokio::time::timeout(HELLO_TIMEOUT, self.handshake(&mut frames, arrival)) => {
                if let Ok(result) = timed {
                    result?
                } else {
                    tracing::debug!("handshake timed out");
                    return Ok(());
                }
            }
        };
        match next {
            Next::Close => Ok(()),
            Next::Local(ctx) => {
                socket::local_session(frames.into_inner(), Arc::clone(self), ctx).await
            }
            Next::Mcp(ctx) => {
                Ok(crate::mcp::serve(Arc::clone(self), ctx, frames.into_inner()).await?)
            }
            Next::Link(source) => {
                self.serve_link(frames.into_inner(), source).await;
                Ok(())
            }
            Next::Proxy { peer } => {
                let mut client = frames.into_inner();
                let mut peer = peer;
                tokio::select! {
                    () = self.stop.cancelled() => {}
                    result = tokio::io::copy_bidirectional(&mut client, &mut peer) => { result?; }
                }
                Ok(())
            }
        }
    }

    /// Negotiates one connection's handshake within the caller's timeout and
    /// shutdown guard, returning what remains to serve.
    async fn handshake(
        self: &Arc<Self>,
        frames: &mut viz_rpc::Frames<Stream>,
        arrival: Arrival,
    ) -> Result<Next> {
        let Some((id, hello)) = read_hello(frames).await? else {
            return Ok(Next::Close);
        };
        if let Arrival::Link(source) = &arrival {
            let here = hello
                .environment
                .as_deref()
                .is_none_or(|environment| environment == self.environment);
            let as_its_peer =
                matches!(&hello.caller, Caller::Peer(peer) if *peer.source == **source);
            if !(here && as_its_peer) {
                let error = Error::invalid(format!(
                    "a session on {source}'s link speaks as {source}, here"
                ));
                reply::<Hello, _>(frames, id, Err(error)).await?;
                return Ok(Next::Close);
            }
        }
        match hello
            .environment
            .as_deref()
            .filter(|environment| *environment != self.environment)
        {
            None => self.local_handshake(frames, hello.caller, id).await,
            Some(target) => {
                if !matches!(hello.caller, Caller::Operator) {
                    refuse(
                        frames,
                        id,
                        ErrorCode::NOT_FOUND,
                        format!("this is environment {}, not {target}", self.environment),
                        Some(HelloError::UnknownEnvironment {
                            expected: target.to_owned(),
                            actual: self.environment.clone(),
                        }),
                    )
                    .await?;
                    return Ok(Next::Close);
                }
                self.proxy_handshake(frames, target.to_owned(), id).await
            }
        }
    }

    async fn local_handshake(
        self: &Arc<Self>,
        frames: &mut viz_rpc::Frames<Stream>,
        caller: Caller,
        id: u64,
    ) -> Result<Next> {
        let ctx = match caller {
            Caller::Operator => CallCtx::operator(Principal::Local),
            Caller::Thread(binding) => {
                let ctx = if self.workspace.tools.admits(&binding) {
                    self.workspace.agent(binding.thread).await
                } else {
                    Err(Error::invalid("invalid thread binding"))
                };
                let ctx = match ctx {
                    Ok(ctx) => ctx,
                    Err(error) => {
                        reply::<Hello, _>(frames, id, Err(error)).await?;
                        return Ok(Next::Close);
                    }
                };
                self.send_hello(frames, id).await?;
                return Ok(Next::Mcp(ctx));
            }
            Caller::Peer(PeerHello { source, delegation })
                if config::valid_name(&source) && source != self.environment =>
            {
                let principal = Principal::Peer(Arc::from(source));
                if delegation {
                    CallCtx::peer(principal)
                } else {
                    CallCtx::operator(principal)
                }
            }
            Caller::Link { source }
                if config::valid_name(&source) && source != self.environment =>
            {
                self.send_hello(frames, id).await?;
                return Ok(Next::Link(source.into()));
            }
            Caller::Peer(_) | Caller::Link { .. } => {
                let error = Error::invalid("invalid peer identity");
                reply::<Hello, _>(frames, id, Err(error)).await?;
                return Ok(Next::Close);
            }
        };
        self.send_hello(frames, id).await?;
        Ok(Next::Local(ctx))
    }

    /// Serves the sessions peer `source` opens on its link until the link
    /// or the server stops. Each is a connection of its own.
    async fn serve_link(self: &Arc<Self>, stream: BufReader<Stream>, source: Arc<str>) {
        tracing::info!(peer = %source, "peer link accepted");
        let (_link, mut incoming) = viz_rpc::Link::start(stream);
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
                () = self.stop.cancelled() => break,
                session = incoming.next() => {
                    let Some(session) = session else { break };
                    let connection = Arc::clone(self)
                        .connection(Box::new(session), Arrival::Link(Arc::clone(&source)));
                    sessions.spawn(async move {
                        if let Err(error) = connection.await {
                            tracing::debug!(
                                error = &error as &dyn std::error::Error,
                                "peer session ended"
                            );
                        }
                    });
                }
                Some(_) = sessions.join_next() => {}
            }
        }
        tracing::info!(peer = %source, "peer link ended");
    }

    async fn proxy_handshake(
        self: &Arc<Self>,
        frames: &mut viz_rpc::Frames<Stream>,
        target: String,
        id: u64,
    ) -> Result<Next> {
        let Some(peer) = self.peers.get(&target) else {
            refuse(
                frames,
                id,
                ErrorCode::NOT_FOUND,
                format!("unknown environment {target}"),
                Some(HelloError::UnknownEnvironment {
                    expected: target,
                    actual: self.environment.clone(),
                }),
            )
            .await?;
            return Ok(Next::Close);
        };
        let reached = self.reach(peer, &target).await;
        let (peer, hello) = match reached {
            Ok(reached) => reached,
            Err(failure) => {
                refuse(frames, id, failure.code, failure.message, failure.data).await?;
                return Ok(Next::Close);
            }
        };
        if !self.check_proxy_target(frames, id, &target, &hello).await? {
            return Ok(Next::Close);
        }
        reply::<Hello, _>(frames, id, Ok(hello)).await?;
        Ok(Next::Proxy { peer })
    }

    /// Opens a session on `peer`'s link for a proxied client, and shakes
    /// hands over it as this server proxying its user.
    async fn reach(
        &self,
        peer: &Peer,
        target: &str,
    ) -> std::result::Result<(BufReader<Stream>, Hello), DialFailure> {
        let session = match peer.open_session().await {
            Ok(session) => session,
            Err(PeerRpcError::Stalled(Stall::Refused(error))) => {
                return Err(DialFailure::from_error(&error, target));
            }
            Err(error) => {
                return Err(DialFailure {
                    code: ErrorCode::UNAVAILABLE,
                    message: format!(
                        "environment {target} is unreachable: {}",
                        viz_rpc::report(&error)
                    ),
                    data: None,
                });
            }
        };
        let hello = PeerIdentity {
            source: &self.environment,
            delegation: false,
        }
        .hello(None);
        viz_rpc::handshake(Box::new(session), &hello)
            .await
            .map_err(|error| DialFailure::from_error(&error, target))
    }

    /// Refuses a peer that answers for another environment.
    async fn check_proxy_target(
        &self,
        frames: &mut viz_rpc::Frames<Stream>,
        id: u64,
        target: &str,
        hello: &Hello,
    ) -> Result<bool> {
        if hello.environment == target {
            return Ok(true);
        }
        refuse(
            frames,
            id,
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

    /// Replies with this server's [`Hello`].
    async fn send_hello(&self, frames: &mut viz_rpc::Frames<Stream>, id: u64) -> Result<()> {
        reply::<Hello, _>(frames, id, Ok(self.hello())).await
    }

    fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            version: VERSION.into(),
            environment: self.environment.clone(),
            environment_id: self.workspace.environment_id(),
            host: self.host.clone(),
            harnesses: self.workspace.list_harnesses(),
            bots: self.workspace.bot_descriptors(),
        }
    }
}

/// What a completed handshake leaves for the connection to serve.
enum Next {
    /// The handshake was answered with a refusal or a closing reply.
    Close,
    Local(CallCtx),
    Mcp(CallCtx),
    Link(Arc<str>),
    Proxy {
        peer: BufReader<Stream>,
    },
}

/// The hello error a gateway returns when dialing a peer fails.
struct DialFailure {
    code: ErrorCode,
    message: String,
    data: Option<HelloError>,
}

impl DialFailure {
    fn from_error(error: &viz_rpc::Error, target: &str) -> Self {
        match error {
            viz_rpc::Error::Protocol { server } => Self {
                code: ErrorCode::INVALID_PARAMS,
                message: format!("environment {target} speaks protocol {server}"),
                data: Some(HelloError::Protocol { server: *server }),
            },
            viz_rpc::Error::Environment { actual, .. } => Self {
                code: ErrorCode::NOT_FOUND,
                message: format!("this is environment {actual}, not {target}"),
                data: Some(HelloError::UnknownEnvironment {
                    expected: target.to_owned(),
                    actual: actual.clone(),
                }),
            },
            viz_rpc::Error::Refused(reason) => Self {
                code: ErrorCode::UNAVAILABLE,
                message: reason.to_string(),
                data: Some(HelloError::Refused(*reason)),
            },
            error @ (viz_rpc::Error::Connect { .. }
            | viz_rpc::Error::Rpc { .. }
            | viz_rpc::Error::Encode { .. }
            | viz_rpc::Error::Decode { .. }
            | viz_rpc::Error::WriteContent(_)
            | viz_rpc::Error::Closed(_)) => Self {
                code: ErrorCode::UNAVAILABLE,
                message: viz_rpc::report(error),
                data: None,
            },
        }
    }
}

/// Reads the first frame as a hello, writing a refusal when it is not one or
/// speaks another protocol version.
///
/// A closed stream is not waiting for a reply, so it returns `None` without
/// writing. The caller bounds the entire handshake, including these replies.
async fn read_hello(frames: &mut viz_rpc::Frames<Stream>) -> Result<Option<(u64, HelloRequest)>> {
    let Some(frame) = frames.next().await? else {
        return Ok(None);
    };
    let request = viz_protocol::decode::<RequestFrame>(&frame).map_err(SessionError::Frame)?;
    let id = request.id;
    if request.method != HELLO {
        let error = Error::invalid("expected a hello request");
        reply::<Hello, _>(frames, id, Err(error)).await?;
        return Ok(None);
    }
    // The version leads the hello in every protocol, so it reads even when
    // the rest of another version's hello would not.
    if viz_protocol::leading_protocol(&request.params.0).ok() != Some(PROTOCOL_VERSION) {
        refuse(
            frames,
            id,
            ErrorCode::INVALID_PARAMS,
            format!("this server speaks protocol {PROTOCOL_VERSION}"),
            Some(HelloError::Protocol {
                server: PROTOCOL_VERSION,
            }),
        )
        .await?;
        return Ok(None);
    }
    match rpc::parse::<HelloRequest>(&request.params.0) {
        Ok(hello) => Ok(Some((id, hello))),
        Err(error) => {
            reply::<Hello, _>(frames, id, Err(error)).await?;
            Ok(None)
        }
    }
}

async fn reply<T: Serialize, R: AsyncRead + AsyncWrite + Unpin>(
    frames: &mut viz_rpc::Frames<R>,
    id: u64,
    result: std::result::Result<T, Error>,
) -> Result<()> {
    write_reply(frames, id, result.map_err(|error| rpc_error(&error))).await
}

async fn write_reply<T: Serialize, R: AsyncRead + AsyncWrite + Unpin>(
    frames: &mut viz_rpc::Frames<R>,
    id: u64,
    result: std::result::Result<T, RpcError>,
) -> Result<()> {
    let frame = encode_value_reply(id, result).map_err(SessionError::Encode)?;
    frames.write(&frame).await?;
    Ok(())
}

async fn refuse<R: AsyncRead + AsyncWrite + Unpin>(
    frames: &mut viz_rpc::Frames<R>,
    id: u64,
    code: ErrorCode,
    message: String,
    data: Option<HelloError>,
) -> Result<()> {
    write_reply::<Hello, _>(
        frames,
        id,
        Err(RpcError {
            code,
            message,
            data: data.map(RpcErrorData::Hello),
        }),
    )
    .await
}
