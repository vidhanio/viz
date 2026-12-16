//! viz's MCP tools for harness sessions, served over ACP-hosted MCP (or the
//! `viz mcp` stdio fallback). Calls are dispatched through the server RPC
//! handlers as the session's own thread.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use rmcp::{
    Json, ServerHandler, handler::server::wrapper::Parameters, tool, tool_handler, tool_router,
};
use serde_json::Value;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use viz_acp::{McpStdio, McpTools};
use viz_protocol::{
    Request, Response, RpcError, ThreadId,
    tools::{
        AgentAnswerArgs, AgentSendArgs, AgentWaitArgs, CancelReminderArgs, ChildArgs, RemindArgs,
        RemindersArgs, SearchArgs, SpawnArgs,
    },
};

use crate::rpc::Rpc;

const TOOL_CALL_CAPACITY: usize = 256;

type ToolResult = Result<Json<Value>, String>;

/// One tool request waiting for the RPC dispatcher.
#[derive(Debug)]
pub(crate) struct ToolCall {
    pub(crate) request: Request,
    pub(crate) reply: oneshot::Sender<Result<Response, RpcError>>,
}

/// Cloneable channel and command template for per-session MCP services.
#[derive(Debug, Clone)]
pub struct ToolHub {
    calls: mpsc::Sender<ToolCall>,
    environment: String,
    command: PathBuf,
    config: Option<PathBuf>,
}

impl ToolHub {
    /// Creates the hub and the dispatcher's call receiver. `config` is the
    /// server's configuration path, forwarded to `viz mcp` for stdio
    /// fallbacks.
    #[must_use]
    pub(crate) fn new(
        environment: &str,
        config: Option<&Path>,
    ) -> (Self, mpsc::Receiver<ToolCall>) {
        let command = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("viz"));
        let config = config.map_or_else(
            || {
                if std::env::var_os(viz_config::CONFIG_ENV).is_some() {
                    viz_config::config_path(None)
                        .ok()
                        .map(|path| std::path::absolute(&path).unwrap_or(path))
                } else {
                    None
                }
            },
            |path| Some(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())),
        );
        let (calls, receiver) = mpsc::channel(TOOL_CALL_CAPACITY);
        (
            Self {
                calls,
                environment: environment.to_owned(),
                command,
                config,
            },
            receiver,
        )
    }

    /// Creates the MCP service for one session acting as `thread`.
    #[must_use]
    pub(crate) fn mcp_tools(&self, thread: &ThreadId) -> McpTools {
        let service = ServerTools {
            calls: self.calls.clone(),
            environment: self.environment.clone(),
            thread: thread.clone(),
        };
        McpTools::new(
            service,
            McpStdio {
                command: self.command.clone(),
                args: self.stdio_args(thread),
                env: Vec::new(),
            },
        )
    }

    fn stdio_args(&self, thread: &ThreadId) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(config) = &self.config {
            args.push("--config".to_owned());
            args.push(config.to_string_lossy().into_owned());
        }
        args.push("mcp".to_owned());
        args.push("--thread".to_owned());
        args.push(thread.to_string());
        args
    }
}

/// Dispatches tool calls through the server RPC handlers.
pub(crate) async fn serve(
    mut calls: mpsc::Receiver<ToolCall>,
    rpc: Arc<Rpc>,
    cancel: CancellationToken,
) {
    let mut running = JoinSet::new();
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            call = calls.recv() => match call {
                Some(ToolCall { request, reply }) => {
                    let rpc = Arc::clone(&rpc);
                    running.spawn(async move {
                        let mut reply = reply;
                        let result = tokio::select! {
                            result = rpc.call(request) => result,
                            () = reply.closed() => return,
                        };
                        let _sent = reply.send(result);
                    });
                }
                None => break,
            },
            Some(_) = running.join_next(), if !running.is_empty() => {}
        }
    }
    running.shutdown().await;
}

#[derive(Debug, Clone)]
struct ServerTools {
    calls: mpsc::Sender<ToolCall>,
    environment: String,
    thread: ThreadId,
}

#[tool_router]
impl ServerTools {
    async fn call(&self, request: Request) -> ToolResult {
        let (reply, response) = oneshot::channel();
        self.calls
            .send(ToolCall { request, reply })
            .await
            .map_err(|_closed| "viz tool dispatcher stopped".to_owned())?;
        let result = response
            .await
            .map_err(|_closed| "viz tool dispatcher stopped".to_owned())?;
        let response = result.map_err(|error| error.to_string())?;
        serde_json::to_value(response)
            .map(Json)
            .map_err(|error| error.to_string())
    }

    #[tool(description = "Spawn a subagent thread for this thread.")]
    async fn agent_spawn(&self, Parameters(args): Parameters<SpawnArgs>) -> ToolResult {
        self.call(args.into_request(self.thread.clone())).await
    }

    #[tool(description = "List this thread's subagents.")]
    async fn agent_list(&self) -> ToolResult {
        self.call(Request::AgentList {
            parent_id: self.thread.clone(),
        })
        .await
    }

    #[tool(description = "Show one subagent's status.")]
    async fn agent_show(&self, Parameters(args): Parameters<ChildArgs>) -> ToolResult {
        self.call(args.into_show_request(&self.environment)).await
    }

    #[tool(description = "Send a follow-up prompt to a subagent.")]
    async fn agent_send(&self, Parameters(args): Parameters<AgentSendArgs>) -> ToolResult {
        self.call(args.into_request(&self.environment)).await
    }

    #[tool(description = "Wait for a subagent to finish or ask a question.")]
    async fn agent_wait(&self, Parameters(args): Parameters<AgentWaitArgs>) -> ToolResult {
        self.call(args.into_request(&self.environment)).await
    }

    #[tool(description = "Answer a subagent's pending question.")]
    async fn agent_answer(&self, Parameters(args): Parameters<AgentAnswerArgs>) -> ToolResult {
        let request = args.into_request(&self.environment)?;
        self.call(request).await
    }

    #[tool(description = "Cancel a subagent's running turn.")]
    async fn agent_cancel(&self, Parameters(args): Parameters<ChildArgs>) -> ToolResult {
        self.call(args.into_cancel_request(&self.environment)).await
    }

    #[tool(description = "Schedule a one-shot reminder or recurring bot timer.")]
    async fn remind(&self, Parameters(args): Parameters<RemindArgs>) -> ToolResult {
        self.call(args.into_request()).await
    }

    #[tool(description = "List scheduled reminders and timers.")]
    async fn reminders(&self, Parameters(args): Parameters<RemindersArgs>) -> ToolResult {
        self.call(args.into_request()).await
    }

    #[tool(description = "Cancel a scheduled reminder or timer.")]
    async fn cancel_reminder(
        &self,
        Parameters(args): Parameters<CancelReminderArgs>,
    ) -> ToolResult {
        self.call(args.into_request()).await
    }

    #[tool(description = "Search transcripts across threads.")]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> ToolResult {
        self.call(args.into_request()).await
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "rmcp prepares tool handlers as async functions"
)]
#[tool_handler(
    name = "viz",
    instructions = "viz thread tools: subagents, reminders, and transcript search"
)]
impl ServerHandler for ServerTools {}
