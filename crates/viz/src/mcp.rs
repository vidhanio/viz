//! `viz mcp`: a thread's viz tools over stdio MCP, backed by the local
//! daemon socket.

use rmcp::{
    Json, ServerHandler, ServiceExt as _, handler::server::wrapper::Parameters, tool, tool_handler,
    tool_router, transport::stdio,
};
use serde_json::Value;
use viz_protocol::{
    Request, ThreadId,
    tools::{
        AgentAnswerArgs, AgentSendArgs, AgentWaitArgs, CancelReminderArgs, ChildArgs, RemindArgs,
        RemindersArgs, SearchArgs, SpawnArgs,
    },
};

use crate::{
    context::Context,
    error::{Error, Result},
};

type ToolResult = std::result::Result<Json<Value>, String>;

/// One thread's MCP bridge to the daemon.
#[derive(Debug, Clone)]
pub struct McpBridge {
    context: Context,
    thread: ThreadId,
}

#[tool_router]
impl McpBridge {
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the MCP service must stay alive until its stdio peer closes"
    )]
    pub async fn relay(
        config: Option<std::path::PathBuf>,
        on: Option<String>,
        thread: ThreadId,
    ) -> Result<()> {
        let context = Context::connect_mcp(config, on).await?;
        let bridge = Self { context, thread };
        let running = bridge
            .serve(stdio())
            .await
            .map_err(|error| Error::Mcp(error.to_string()))?;
        match running.waiting().await {
            Ok(quit) => drop(quit),
            Err(error) => return Err(Error::Mcp(error.to_string())),
        }
        Ok(())
    }

    async fn call(&self, request: Request) -> ToolResult {
        let response = self
            .context
            .request(request)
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
        self.call(args.into_show_request(self.context.environment()))
            .await
    }

    #[tool(description = "Send a follow-up prompt to a subagent.")]
    async fn agent_send(&self, Parameters(args): Parameters<AgentSendArgs>) -> ToolResult {
        self.call(args.into_request(self.context.environment()))
            .await
    }

    #[tool(description = "Wait for a subagent to finish or ask a question.")]
    async fn agent_wait(&self, Parameters(args): Parameters<AgentWaitArgs>) -> ToolResult {
        self.call(args.into_request(self.context.environment()))
            .await
    }

    #[tool(description = "Answer a subagent's pending question.")]
    async fn agent_answer(&self, Parameters(args): Parameters<AgentAnswerArgs>) -> ToolResult {
        let request = args.into_request(self.context.environment())?;
        self.call(request).await
    }

    #[tool(description = "Cancel a subagent's running turn.")]
    async fn agent_cancel(&self, Parameters(args): Parameters<ChildArgs>) -> ToolResult {
        self.call(args.into_cancel_request(self.context.environment()))
            .await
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
impl ServerHandler for McpBridge {}
