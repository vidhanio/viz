use std::collections::BTreeMap;

use rmcp::{
    Json, ServerHandler, ServiceExt as _, handler::server::wrapper::Parameters, tool, tool_handler,
    tool_router, transport::stdio,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use viz_protocol::{Request, RequestId, ThreadId, ThreadRef, TimerId, WorktreeMode};

use crate::{
    answer::AnswerInput,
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

    fn child_ref(&self, child: ThreadId, env: Option<String>) -> ThreadRef {
        let mut reference = self.context.child_ref(child);
        if let Some(env) = env {
            reference.env = env;
        }
        reference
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
        let worktree = match args.worktree {
            None | Some(WorktreeArg::Inherit) => WorktreeMode::Inherit,
            Some(WorktreeArg::Isolated) => WorktreeMode::Isolated,
        };
        self.call(Request::AgentSpawn {
            parent_id: self.thread.clone(),
            prompt: args.prompt,
            title: args.title,
            env: args.env,
            worktree,
            harness: args.harness,
            model: args.model,
            dedup_key: args.key,
        })
        .await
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
        self.call(Request::AgentShow {
            child: self.child_ref(args.child, args.env),
        })
        .await
    }

    #[tool(description = "Send a follow-up prompt to a subagent.")]
    async fn agent_send(&self, Parameters(args): Parameters<AgentSendArgs>) -> ToolResult {
        self.call(Request::AgentSend {
            child: self.child_ref(args.child, args.env),
            text: args.text,
            attachments: Vec::new(),
        })
        .await
    }

    #[tool(description = "Wait for a subagent to finish or ask a question.")]
    async fn agent_wait(&self, Parameters(args): Parameters<AgentWaitArgs>) -> ToolResult {
        self.call(Request::AgentWait {
            child: self.child_ref(args.child, args.env),
            timeout_ms: args.timeout_ms,
        })
        .await
    }

    #[tool(description = "Answer a subagent's pending question.")]
    async fn agent_answer(&self, Parameters(args): Parameters<AgentAnswerArgs>) -> ToolResult {
        let AgentAnswerArgs {
            child,
            request_id,
            env,
            option_id,
            fields,
            json_fields,
            decline,
            cancel,
        } = args;
        let fields = fields
            .unwrap_or_default()
            .into_iter()
            .map(|(name, value)| (name, Value::String(value)))
            .chain(json_fields.unwrap_or_default())
            .collect();
        let answer = AnswerInput {
            option: option_id,
            fields,
            decline: decline.unwrap_or(false),
            cancel: cancel.unwrap_or(false),
        }
        .resolve()?;
        self.call(Request::AgentAnswer {
            child: self.child_ref(child, env),
            request_id,
            answer,
        })
        .await
    }

    #[tool(description = "Cancel a subagent's running turn.")]
    async fn agent_cancel(&self, Parameters(args): Parameters<ChildArgs>) -> ToolResult {
        self.call(Request::AgentCancel {
            child: self.child_ref(args.child, args.env),
        })
        .await
    }

    #[tool(description = "Schedule a one-shot reminder or recurring bot timer.")]
    async fn remind(&self, Parameters(args): Parameters<RemindArgs>) -> ToolResult {
        self.call(Request::BotRemind {
            bot: args.bot,
            due_at: args.due_at,
            recurrence: args.recurrence,
            prompt: args.prompt,
            reply_to: args.reply_to,
        })
        .await
    }

    #[tool(description = "List scheduled reminders and timers.")]
    async fn reminders(&self, Parameters(args): Parameters<RemindersArgs>) -> ToolResult {
        self.call(Request::BotReminders { bot: args.bot }).await
    }

    #[tool(description = "Cancel a scheduled reminder or timer.")]
    async fn cancel_reminder(
        &self,
        Parameters(args): Parameters<CancelReminderArgs>,
    ) -> ToolResult {
        self.call(Request::BotCancelReminder { id: args.id }).await
    }

    #[tool(description = "Search transcripts across threads.")]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> ToolResult {
        self.call(Request::Search {
            query: args.query,
            thread_id: args.thread_id,
            limit: args.limit,
        })
        .await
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
#[derive(Debug, Deserialize, JsonSchema)]
struct SpawnArgs {
    prompt: String,
    title: Option<String>,
    env: Option<String>,
    worktree: Option<WorktreeArg>,
    harness: Option<String>,
    model: Option<String>,
    key: Option<String>,
}
#[derive(Debug, Deserialize, JsonSchema)]
enum WorktreeArg {
    Inherit,
    Isolated,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct ChildArgs {
    #[schemars(with = "String")]
    child: ThreadId,
    env: Option<String>,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct AgentSendArgs {
    #[schemars(with = "String")]
    child: ThreadId,
    text: String,
    env: Option<String>,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct AgentWaitArgs {
    #[schemars(with = "String")]
    child: ThreadId,
    timeout_ms: Option<u64>,
    env: Option<String>,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct AgentAnswerArgs {
    #[schemars(with = "String")]
    child: ThreadId,
    #[schemars(with = "String")]
    request_id: RequestId,
    env: Option<String>,
    option_id: Option<String>,
    fields: Option<BTreeMap<String, String>>,
    json_fields: Option<BTreeMap<String, Value>>,
    decline: Option<bool>,
    cancel: Option<bool>,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct RemindArgs {
    bot: String,
    due_at: i64,
    prompt: String,
    recurrence: Option<String>,
    reply_to: Option<String>,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct RemindersArgs {
    bot: Option<String>,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct CancelReminderArgs {
    #[schemars(with = "String")]
    id: TimerId,
}
#[derive(Debug, Deserialize, JsonSchema)]
struct SearchArgs {
    query: String,
    #[schemars(with = "String")]
    thread_id: Option<ThreadId>,
    limit: Option<u32>,
}
