//! viz's MCP tool server as a harness reaches it: over the ACP connection
//! (`mcp/message`) when the harness advertises `mcpCapabilities.acp`,
//! otherwise as a stdio subprocess (`viz mcp --thread <id>`).
//!
//! The tools themselves are any `rmcp` server; this module only carries its
//! messages.

use std::{fmt, path::PathBuf, sync::Arc};

use agent_client_protocol::v1::schema::{
    EnvVariable, McpError, McpServer, McpServerAcp, McpServerAcpId, McpServerStdio,
    MessageMcpRequest, MessageMcpResponse,
};
use rmcp::{
    RoleServer, Service, ServiceExt as _,
    model::{ClientJsonRpcMessage, ErrorCode, ServerJsonRpcMessage},
    service::{DynService, serve_directly},
    transport::OneshotTransport,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Builds one handler for one MCP message.
type ServiceFactory = dyn Fn() -> Box<dyn DynService<RoleServer>> + Send + Sync;

/// viz's MCP tools for one session.
#[derive(Clone)]
pub struct McpTools {
    service: Arc<ServiceFactory>,
    stdio: McpStdio,
}

/// The stdio subprocess a harness runs when it cannot reach MCP over ACP.
#[derive(Clone, PartialEq, Eq)]
pub struct McpStdio {
    /// Executable, normally the `viz` binary.
    pub command: PathBuf,
    /// Arguments, normally `["mcp", "--thread", <id>]`.
    pub args: Vec<String>,
    /// Extra environment for the subprocess.
    pub env: Vec<(String, String)>,
}

impl McpTools {
    /// The server name harnesses see.
    pub const NAME: &str = "viz";

    /// Serves `service` over ACP, or declares `stdio` to harnesses that only
    /// run MCP subprocesses. Each `mcp/message` is handled by a fresh clone of
    /// `service`, so it must be cheap to clone and keep its state elsewhere.
    pub fn new<S>(service: S, stdio: McpStdio) -> Self
    where
        S: Service<RoleServer> + Clone + Send + Sync,
    {
        Self {
            service: Arc::new(move || service.clone().into_dyn()),
            stdio,
        }
    }

    /// The declaration sent with `session/new`, `load`, or `resume`.
    #[must_use]
    pub fn declare(&self, over_acp: bool) -> McpServer {
        if over_acp {
            return McpServer::Acp(McpServerAcp::new(
                Self::NAME,
                McpServerAcpId::new(Self::NAME),
            ));
        }
        let env = self
            .stdio
            .env
            .iter()
            .map(|(name, value)| EnvVariable::new(name, value))
            .collect();
        McpServer::Stdio(
            McpServerStdio::new(Self::NAME, &self.stdio.command)
                .args(self.stdio.args.clone())
                .env(env),
        )
    }

    /// Answers one MCP message the harness sent over ACP.
    ///
    /// MCP-over-ACP has no connection lifecycle, so each request is served
    /// directly by a fresh handler, and notifications are acknowledged
    /// without one.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the handler must keep running until its answer is read"
    )]
    pub async fn serve(&self, request: MessageMcpRequest) -> MessageMcpResponse {
        if request.server_id.0.as_ref() != Self::NAME {
            return Self::error(ErrorCode::INVALID_PARAMS, "unknown MCP server");
        }
        if request.method.starts_with("notifications/") {
            return MessageMcpResponse::success(Value::Null);
        }
        let id = request.request_id.0.to_string();
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": request.method,
            "params": request.params,
        });
        let message: ClientJsonRpcMessage = match serde_json::from_value(message) {
            Ok(message) => message,
            Err(error) => return Self::error(ErrorCode::METHOD_NOT_FOUND, error),
        };
        let (transport, output) = OneshotTransport::<RoleServer>::new(message);
        let running = serve_directly((self.service)(), transport, None);
        let response = Self::answer(&id, output).await;
        if let Err(error) = running.cancel().await {
            tracing::debug!(%error, "MCP handler task failed");
        }
        response
    }

    /// The handler's answer to request `id`. Server-initiated notifications
    /// and requests have no route back over `mcp/message`, so they are
    /// skipped.
    async fn answer(
        id: &str,
        mut output: mpsc::Receiver<ServerJsonRpcMessage>,
    ) -> MessageMcpResponse {
        while let Some(message) = output.recv().await {
            let Ok(Value::Object(mut message)) = serde_json::to_value(message) else {
                continue;
            };
            if message.get("id").and_then(Value::as_str) != Some(id) {
                continue;
            }
            if let Some(result) = message.remove("result") {
                return MessageMcpResponse::success(result);
            }
            if let Some(error) = message.remove("error") {
                return serde_json::from_value(error).map_or_else(
                    |error| Self::error(ErrorCode::INTERNAL_ERROR, error),
                    MessageMcpResponse::error,
                );
            }
        }
        Self::error(ErrorCode::INTERNAL_ERROR, "MCP server closed")
    }

    fn error(code: ErrorCode, message: impl fmt::Display) -> MessageMcpResponse {
        MessageMcpResponse::error(McpError::new(code.0, message.to_string()))
    }
}

impl fmt::Debug for McpTools {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpTools")
            .field("stdio", &self.stdio)
            .finish_non_exhaustive()
    }
}

/// Shows variable names only: their values can be credentials.
impl fmt::Debug for McpStdio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env: Vec<&str> = self
            .env
            .iter()
            .map(|(name, _value)| name.as_str())
            .collect();
        f.debug_struct("McpStdio")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &env)
            .finish()
    }
}
