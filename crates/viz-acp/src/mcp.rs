//! viz's MCP server for a session's thread, as its harness reaches it: over
//! the ACP connection itself when the harness can (`mcp/message`), otherwise
//! as a stdio subprocess.

use std::{fmt, future::Future, path::PathBuf, sync::Arc};

use agent_client_protocol::Error;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::{
    interaction::Answer,
    options::Capabilities,
    schema::{
        EnvVariable, McpError, McpServer, McpServerAcp, McpServerAcpId, McpServerStdio,
        MessageMcpRequest, MessageMcpResponse,
    },
    v1::wire,
};

/// The name a harness knows viz's MCP server by, and its id on the ACP
/// connection, which carries one thread's sessions.
const NAME: &str = "viz";

/// viz's MCP server for one thread, as a stdio subprocess the harness runs.
#[derive(Clone)]
pub struct ToolServer {
    pub command: PathBuf,
    pub args: Vec<String>,
    /// Holds the thread's binding, so it stays out of argv and logs.
    pub env: Vec<(String, String)>,
}

/// Leaves out `env`, which holds the binding.
impl fmt::Debug for ToolServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolServer")
            .field("command", &self.command)
            .field("args", &self.args)
            .finish_non_exhaustive()
    }
}

/// How a harness reaches viz's MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Over the ACP connection, served by the connection's [`ToolHost`].
    Acp,
    /// As the [`ToolServer`] subprocess.
    Stdio,
}

impl Transport {
    /// The best way `capabilities` leave for the harness to reach the server.
    pub(crate) const fn of(capabilities: &Capabilities) -> Option<Self> {
        if capabilities.mcp_acp {
            Some(Self::Acp)
        } else if capabilities.mcp_stdio {
            Some(Self::Stdio)
        } else {
            None
        }
    }
}

impl ToolServer {
    /// The server as a v2 harness is told of it.
    pub(crate) fn declare(&self, transport: Transport) -> McpServer {
        match transport {
            Transport::Acp => McpServer::Acp(McpServerAcp::new(NAME, McpServerAcpId::new(NAME))),
            Transport::Stdio => McpServer::Stdio(
                McpServerStdio::new(NAME, &self.command)
                    .args(self.args.clone())
                    .env(
                        self.env
                            .iter()
                            .map(|(name, value)| EnvVariable::new(name, value))
                            .collect(),
                    ),
            ),
        }
    }

    /// The server as a v1 harness is told of it.
    pub(crate) fn declare_v1(&self, transport: Transport) -> wire::McpServer {
        match transport {
            Transport::Acp => wire::McpServer::Acp(wire::McpServerAcp::new(
                NAME,
                wire::McpServerAcpId::new(NAME),
            )),
            Transport::Stdio => wire::McpServer::Stdio(
                wire::McpServerStdio::new(NAME, &self.command)
                    .args(self.args.clone())
                    .env(
                        self.env
                            .iter()
                            .map(|(name, value)| wire::EnvVariable::new(name, value))
                            .collect(),
                    ),
            ),
        }
    }
}

/// One request for viz's MCP server that reached it over ACP. Dropping
/// `reply` answers that the request was cancelled; a cancelled request drops
/// it, which closes the reply channel.
#[derive(Debug)]
pub struct ToolMessage {
    pub method: String,
    pub params: Value,
    pub reply: oneshot::Sender<Result<Value, ToolFailure>>,
}

/// An MCP request's error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFailure {
    /// A JSON-RPC error code.
    pub code: i32,
    pub message: String,
}

/// Takes a thread's [`ToolMessage`]s, so a connection can serve its
/// harness's tool calls over ACP.
#[derive(Clone)]
pub struct ToolHost(Arc<dyn Fn(ToolMessage) + Send + Sync>);

impl ToolHost {
    pub fn new(take: impl Fn(ToolMessage) + Send + Sync + 'static) -> Self {
        Self(Arc::new(take))
    }

    /// The answer to `request`, once its server answers it.
    pub(crate) fn serve(
        &self,
        request: MessageMcpRequest,
    ) -> Result<impl Future<Output = Answer> + Send + 'static, Error> {
        if &*request.server_id.0 != NAME {
            return Err(Error::invalid_params().data(format!(
                "no MCP server {} on this connection",
                request.server_id
            )));
        }
        let (reply, answer) = oneshot::channel();
        (self.0)(ToolMessage {
            method: request.method,
            params: request.params.map_or(Value::Null, Value::Object),
            reply,
        });
        Ok(async move {
            let response = match answer.await {
                Ok(Ok(result)) => MessageMcpResponse::success(result),
                Ok(Err(failure)) => {
                    MessageMcpResponse::error(McpError::new(failure.code, failure.message))
                }
                Err(_dropped) => return Err(Error::request_cancelled()),
            };
            serde_json::to_value(response).map_err(Error::into_internal_error)
        })
    }
}

impl fmt::Debug for ToolHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolHost").finish_non_exhaustive()
    }
}
