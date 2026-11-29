//! ACP client handle and initialization handshake.

use std::{fmt, future::Future, path::Path, sync::Arc, time::Duration};

use agent_client_protocol::{JsonRpcRequest, schema::ProtocolVersion};
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{
    Error, HarnessConfig,
    capabilities::Capabilities,
    connection::{Connection, OUTGOING_CAPACITY, UpdateSink},
    error::Result,
    interaction::{self, ClientEvents},
    local_io::Host,
    mcp::McpEndpoint,
    process::Harnesses,
    schema::{CancelNotification, Implementation, InitializeRequest},
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// A running, initialized ACP harness. Dropping it shuts the process down.
pub struct Client {
    pub(super) connection: Arc<Connection>,
    capabilities: Capabilities,
    label: String,
    has_mcp_endpoint: bool,
    stop: CancellationToken,
    dead: CancellationToken,
    _shutdown: DropGuard,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Launches the harness in `cwd` and negotiates ACP v1.
    ///
    /// # Errors
    /// Returns an error when the process cannot start or initialization fails.
    pub async fn start(
        harnesses: &Harnesses,
        config: &HarnessConfig,
        cwd: &Path,
        updates: UpdateSink,
        events: ClientEvents,
    ) -> Result<Self> {
        Self::start_with_endpoint(harnesses, config, cwd, updates, events, None).await
    }

    pub(super) async fn start_with_endpoint(
        harnesses: &Harnesses,
        config: &HarnessConfig,
        cwd: &Path,
        updates: UpdateSink,
        events: ClientEvents,
        endpoint: Option<McpEndpoint>,
    ) -> Result<Self> {
        let label = config.command.clone();
        let host = Host::new(events.terminals, cwd, harnesses.exits()).await?;
        let (outgoing, lines) = mpsc::channel(OUTGOING_CAPACITY);
        let capabilities = events.capabilities();
        let has_mcp_endpoint = endpoint.is_some();
        let connection = Arc::new(Connection::new(
            outgoing,
            interaction::Incoming::new(events, host, endpoint),
        ));
        let stop = CancellationToken::new();
        let shutdown = stop.clone().drop_guard();
        let dead = harnesses
            .launch(
                config,
                cwd,
                Arc::clone(&connection),
                lines,
                updates,
                stop.clone(),
            )
            .await?;

        let hello = connection.request(
            InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(capabilities)
                .client_info(Implementation::new("viz", env!("CARGO_PKG_VERSION")).title("viz")),
            None,
        );
        let hello = match tokio::time::timeout(INITIALIZE_TIMEOUT, hello).await {
            Ok(Ok(hello)) if hello.protocol_version == ProtocolVersion::V1 => Ok(hello),
            Ok(Ok(hello)) => Err(Error::Version(hello.protocol_version.as_u16())),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(Error::Timeout("initialize".to_owned())),
        };
        if hello.is_err() {
            stop.cancel();
            dead.cancelled().await;
        }
        let hello = hello?;
        let capabilities = Capabilities::from(&hello);
        Ok(Self {
            connection,
            capabilities,
            label,
            has_mcp_endpoint,
            stop,
            dead,
            _shutdown: shutdown,
        })
    }

    /// Capability decisions for optional methods and content.
    #[must_use]
    pub const fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// The harness command, for messages.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether the ACP reader has terminated.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.stop.is_cancelled()
            || self.connection.closed.is_cancelled()
            || self.connection.failed.is_cancelled()
    }

    /// Resolves after stdout has been drained or the connection fails.
    pub fn closed(&self) -> impl Future<Output = String> + Send + 'static {
        let connection = Arc::clone(&self.connection);
        async move {
            connection.closed.cancelled().await;
            connection.reason()
        }
    }

    /// Sends a typed ACP request. Dropping the future sends `$/cancel_request`.
    ///
    /// # Errors
    /// Returns transport, protocol, or decoding errors.
    pub async fn request<R: JsonRpcRequest>(&self, request: R) -> Result<R::Response> {
        let method = request.method().to_owned();
        self.with_deadline(method, self.connection.request(request, None))
            .await
    }

    pub(crate) async fn with_deadline<T>(
        &self,
        operation: String,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if let Ok(result) = tokio::time::timeout(CONTROL_TIMEOUT, work).await {
            result
        } else {
            self.close().await;
            Err(Error::Timeout(operation))
        }
    }

    /// Stops the harness and waits for process and host cleanup.
    pub async fn close(&self) {
        self.stop.cancel();
        self.dead.cancelled().await;
    }

    pub(super) fn prompt_with_boundary(
        &self,
        request: crate::schema::PromptRequest,
        on_response: impl FnOnce() + Send + 'static,
    ) -> impl Future<Output = Result<crate::schema::PromptResponse>> + Send + 'static {
        let connection = Arc::clone(&self.connection);
        async move {
            connection
                .request(request, Some(Box::new(on_response)))
                .await
        }
    }

    pub(super) fn terminal_output(
        &self,
        session: &crate::schema::SessionId,
        terminal: &crate::schema::TerminalId,
    ) -> Option<crate::schema::TerminalOutputResponse> {
        self.connection.incoming.host.tool_output(session, terminal)
    }

    pub(super) const fn has_mcp_endpoint(&self) -> bool {
        self.has_mcp_endpoint
    }

    /// Cancels the active turn and pending permission requests for that
    /// session.
    ///
    /// # Errors
    /// Returns an error when the notification cannot be sent.
    pub async fn cancel(&self, session: &str) -> Result<()> {
        self.connection.incoming.cancel_session(session);
        self.connection
            .notify(
                &CancelNotification::new(session.to_owned()),
                CANCEL_WRITE_TIMEOUT,
            )
            .await
    }

    /// Best-effort synchronous cancellation for `Drop` guards.
    pub fn try_cancel(&self, session: &str) {
        self.connection.incoming.cancel_session(session);
        self.connection
            .try_notify(&CancelNotification::new(session.to_owned()));
    }
}

/// Runs one disposable harness operation within a shared startup and RPC
/// budget.
pub async fn with_agent<T>(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    cwd: &Path,
    timeout: Duration,
    updates: UpdateSink,
    work: impl AsyncFnOnce(&Client) -> Result<T>,
) -> Result<T> {
    let deadline = tokio::time::Instant::now() + timeout;
    let timed_out = || Error::Timeout(format!("{} disposable operation", config.command));
    let agent = tokio::time::timeout_at(
        deadline,
        Client::start(harnesses, config, cwd, updates, ClientEvents::default()),
    )
    .await
    .map_err(|_| timed_out())??;
    let result = tokio::time::timeout_at(deadline, work(&agent)).await;
    agent.close().await;
    result.map_err(|_| timed_out())?
}
