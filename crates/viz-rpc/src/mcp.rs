//! One shared rmcp service exposing viz's thread tools over an RPC client.

use std::sync::Arc;

use rmcp::{
    Json, ServerHandler, handler::server::wrapper::Parameters, tool, tool_handler, tool_router,
};
use serde_json::Value;
use tokio::sync::OnceCell;
use viz_config::Endpoint;
use viz_protocol::{
    Request, Response, ThreadId,
    tools::{
        AgentAnswerArgs, AgentSendArgs, AgentWaitArgs, CancelReminderArgs, ChildArgs, RemindArgs,
        RemindersArgs, SearchArgs, SpawnArgs,
    },
};

use crate::Client;

type ToolResult = Result<Json<Value>, String>;

#[derive(Debug, Clone)]
enum Connection {
    Ready(Client),
    Lazy {
        endpoint: Endpoint,
        client: Arc<OnceCell<Client>>,
    },
}

/// MCP tools acting as one thread over a lazily or eagerly connected daemon
/// client.
#[derive(Debug, Clone)]
pub struct McpService {
    thread: ThreadId,
    environment: String,
    connection: Connection,
}

#[tool_router]
impl McpService {
    /// Uses an already connected client.
    #[must_use]
    pub fn ready(client: Client, environment: impl Into<String>, thread: ThreadId) -> Self {
        Self {
            thread,
            environment: environment.into(),
            connection: Connection::Ready(client),
        }
    }

    /// Connects to `endpoint` on the first tool call.
    #[must_use]
    pub fn lazy(endpoint: Endpoint, environment: impl Into<String>, thread: ThreadId) -> Self {
        Self {
            thread,
            environment: environment.into(),
            connection: Connection::Lazy {
                endpoint,
                client: Arc::new(OnceCell::new()),
            },
        }
    }

    async fn client(&self) -> Result<Client, String> {
        match &self.connection {
            Connection::Ready(client) => Ok(client.clone()),
            Connection::Lazy { endpoint, client } => {
                let client = client
                    .get_or_try_init(|| async {
                        Client::connect(endpoint)
                            .await
                            .map_err(|error| error.to_string())
                    })
                    .await?;
                Ok(client.clone())
            }
        }
    }

    async fn call(&self, request: Request) -> ToolResult {
        let client = self.client().await?;
        let response: Response = client
            .call(request)
            .await
            .map_err(|error| error.to_string())?;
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
impl ServerHandler for McpService {}
