//! viz's MCP server for a session's thread, as its harness reaches it: over
//! the ACP connection itself when the harness can (`mcp/message`), otherwise
//! as a stdio subprocess.

use std::{fmt, future::Future, path::PathBuf, sync::Arc};

use agent_client_protocol::Error;
use serde_json::Value;
use tokio::sync::oneshot;
use viz_protocol::SegmentBinding;

use crate::{
    interaction::Answer,
    options::Capabilities,
    schema::{
        EnvVariable, McpError, McpServer, McpServerAcp, McpServerAcpId, McpServerStdio,
        MessageMcpRequest, MessageMcpResponse,
    },
    v1::wire,
};

/// The name a harness knows viz's MCP server by.
const NAME: &str = "viz";

/// viz's MCP server for one session, bound to the segment it runs in.
#[derive(Clone)]
pub struct ToolServer {
    /// `viz mcp`, as a stdio subprocess the harness runs.
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// What every call presents: in the subprocess's environment, or as the
    /// server's id on the ACP connection. It stays out of argv and logs.
    pub binding: SegmentBinding,
}

/// Leaves out `binding`'s proof.
impl fmt::Debug for ToolServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolServer")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("binding", &self.binding)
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
    /// The subprocess's environment: `env` and the binding.
    fn environment(&self) -> impl Iterator<Item = (&str, String)> {
        self.env
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .chain([(SegmentBinding::ENV, self.binding.to_string())])
    }

    /// The server as a v2 harness is told of it.
    pub(crate) fn declare(&self, transport: Transport) -> McpServer {
        match transport {
            Transport::Acp => McpServer::Acp(McpServerAcp::new(
                NAME,
                McpServerAcpId::new(self.binding.to_string()),
            )),
            Transport::Stdio => McpServer::Stdio(
                McpServerStdio::new(NAME, &self.command)
                    .args(self.args.clone())
                    .env(
                        self.environment()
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
                wire::McpServerAcpId::new(self.binding.to_string()),
            )),
            Transport::Stdio => wire::McpServer::Stdio(
                wire::McpServerStdio::new(NAME, &self.command)
                    .args(self.args.clone())
                    .env(
                        self.environment()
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
    /// The server id the harness addressed: the binding of the session it
    /// was declared to, for the server to check on every call.
    pub binding: SegmentBinding,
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
        let binding = request.server_id.0.parse().map_err(|_invalid| {
            Error::invalid_params().data(format!(
                "no MCP server {} on this connection",
                request.server_id
            ))
        })?;
        let (reply, answer) = oneshot::channel();
        (self.0)(ToolMessage {
            binding,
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
