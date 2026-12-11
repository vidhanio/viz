//! The Unix-socket server: hello handshake, local sessions, and peer proxying.

pub(crate) mod socket;

use std::{future::Future, sync::Arc, time::Duration};

use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UnixStream,
    sync::{Semaphore, mpsc},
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
    environments::Peers,
    error::Error,
    rpc::{self, CallCtx, Principal},
    wire::{encode_value_reply, rpc_error},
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

pub(crate) struct Server {
    pub(crate) workspace: Arc<Workspace>,
    pub(crate) peers: Arc<Peers>,
    pub(crate) delegations: Arc<Delegations>,
    pub(crate) environment: String,
    pub(crate) host: HostId,
    /// Bounds memory held by concurrent whole-value transfers.
    pub(crate) bulk: Arc<Semaphore>,
    pub(crate) stop: CancellationToken,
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
        let connections = TaskTracker::new();
        let outcome = loop {
            let stream = tokio::select! {
                () = self.stop.cancelled() => break Ok(()),
                accepted = unix.accept() => match accepted {
                    Ok(stream) => stream,
                    Err(error) => break Err(crate::Failure::Serve(error)),
                },
            };
            let server = Arc::clone(self);
            connections.spawn(async move {
                if let Err(error) = server.connection(stream).await {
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

    /// Reads one hello frame, answers it, and hands the connection to either a
    /// local session or a peer proxy.
    async fn connection(self: &Arc<Self>, stream: UnixStream) -> Result<()> {
        let mut frames = viz_rpc::Frames::new(stream);
        let Some((id, hello)) = read_hello(&mut frames, &self.stop).await? else {
            return Ok(());
        };
        match hello
            .environment
            .as_deref()
            .filter(|environment| *environment != self.environment)
        {
            None => self.local(frames, hello.caller, id).await,
            Some(target) => {
                if !matches!(hello.caller, Caller::Operator) {
                    refuse(
                        &mut frames,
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
                self.proxy(frames, target.to_owned(), id).await
            }
        }
    }

    async fn local(
        self: &Arc<Self>,
        mut frames: viz_rpc::Frames<UnixStream>,
        caller: Caller,
        id: u64,
    ) -> Result<()> {
        let ctx = match caller {
            Caller::Operator => CallCtx::operator(Principal::Local),
            Caller::Thread(binding) => {
                if !self.workspace.tools.admits(&binding) {
                    let error = Error::invalid("invalid thread binding");
                    reply::<Hello, _>(&mut frames, id, Err(error)).await?;
                    return Ok(());
                }
                reply::<Hello, _>(&mut frames, id, Ok(self.hello())).await?;
                let ctx = CallCtx::thread(binding.thread);
                return Ok(crate::mcp::serve(Arc::clone(self), ctx, frames.into_inner()).await?);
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
            Caller::Peer(_) => {
                let error = Error::invalid("invalid peer identity");
                reply::<Hello, _>(&mut frames, id, Err(error)).await?;
                return Ok(());
            }
        };
        reply::<Hello, _>(&mut frames, id, Ok(self.hello())).await?;
        let stream = frames.into_inner();
        socket::local_session(stream, Arc::clone(self), ctx).await
    }

    async fn proxy(
        self: &Arc<Self>,
        mut frames: viz_rpc::Frames<UnixStream>,
        target: String,
        id: u64,
    ) -> Result<()> {
        let Some(peer) = self.peers.get(&target) else {
            refuse(
                &mut frames,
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
                reply::<Hello, _>(&mut frames, id, Err(error)).await?;
                return Ok(());
            }
            result = viz_rpc::dial(&endpoint, &hello) => result,
        } {
            Ok(connected) => connected,
            Err(error) => {
                let failure = DialFailure::from_error(&error, &target);
                refuse(&mut frames, id, failure.code, failure.message, failure.data).await?;
                return Ok(());
            }
        };
        if !self
            .check_proxy_target(&mut frames, id, &target, &hello)
            .await?
        {
            return Ok(());
        }
        reply::<Hello, _>(&mut frames, id, Ok(hello)).await?;
        if !self.peers.reachable(&target) {
            self.peers.wake(&target);
        }
        let mut client = frames.into_inner();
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
        frames: &mut viz_rpc::Frames<UnixStream>,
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

    fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            version: VERSION.into(),
            environment: self.environment.clone(),
            host: self.host.clone(),
        }
    }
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
            viz_rpc::Error::Ssh {
                message,
                permanent: true,
            } => Self {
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
/// A closed stream or a client that missed the hello deadline is not waiting
/// for a reply, so both return `None` without writing.
async fn read_hello(
    frames: &mut viz_rpc::Frames<UnixStream>,
    stop: &CancellationToken,
) -> Result<Option<(u64, HelloRequest)>> {
    let frame = tokio::select! {
        () = stop.cancelled() => return Ok(None),
        result = tokio::time::timeout(HELLO_TIMEOUT, frames.next()) => match result {
            Ok(Ok(Some(frame))) => frame,
            Ok(Ok(None)) | Err(_) => return Ok(None),
            Ok(Err(error)) => return Err(error.into()),
        },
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
