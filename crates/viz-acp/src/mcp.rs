//! viz's MCP tools over ACP (`mcp/message`) or as a stdio subprocess.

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

type ServiceFactory = dyn Fn() -> Box<dyn DynService<RoleServer>> + Send + Sync;

#[derive(Clone)]
pub struct McpTools {
    service: Arc<ServiceFactory>,
    stdio: McpStdio,
}

#[derive(Clone, PartialEq, Eq)]
pub struct McpStdio {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl McpTools {
    pub const NAME: &str = "viz";

    pub fn new<S>(service: S, stdio: McpStdio) -> Self
    where
        S: Service<RoleServer> + Clone + Send + Sync,
    {
        Self {
            service: Arc::new(move || service.clone().into_dyn()),
            stdio,
        }
    }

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

impl fmt::Debug for McpStdio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("McpStdio")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &env)
            .finish()
    }
}
