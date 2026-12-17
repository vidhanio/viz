use clap::{Args, Subcommand};
use clap_complete::ArgValueCompleter;
use viz_protocol::{Request, Response, ThreadId, ThreadSettings, WorktreeMode};

use crate::{
    completers::Value as CompletionValue,
    context::Context,
    error::{Error, Exit, Result},
    settings::SettingsArgs,
    thread::AnswerArgs,
};
#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Spawn a subagent thread.
    Spawn(SpawnArgs),
    /// List a parent thread's subagents.
    List(ListArgs),
    /// Show one subagent's status.
    Show {
        /// Subagent thread identifier.
        #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
        child: ThreadId,
    },
    /// Wait for a subagent to finish or block on a question.
    Wait(WaitArgs),
    /// Send a follow-up prompt to a subagent.
    Send(SendArgs),
    /// Answer a subagent's pending question.
    Answer(AnswerCmdArgs),
    /// Cancel a subagent's running turn.
    Cancel {
        /// Subagent thread identifier.
        #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
        child: ThreadId,
    },
}
impl AgentCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Spawn(args) => Self::spawn(context, args).await,
            Self::List(args) => Self::list(context, args).await,
            Self::Show { child } => Self::show(context, child).await,
            Self::Wait(args) => Self::wait(context, args).await,
            Self::Send(args) => Self::send(context, args).await,
            Self::Answer(args) => Self::answer(context, args).await,
            Self::Cancel { child } => Self::cancel(context, child).await,
        }
    }

    async fn spawn(context: &Context, args: SpawnArgs) -> Result<Exit> {
        let prompt = args.prompt.join(" ");
        if prompt.trim().is_empty() {
            return Err(Error::InvalidInput("subagent prompt is empty".into()));
        }
        let worktree = if args.worktree {
            WorktreeMode::Isolated
        } else {
            WorktreeMode::Inherit
        };
        let response = context
            .request(Request::AgentSpawn {
                parent_id: Context::calling_thread(args.parent, "--parent")?,
                prompt,
                title: args.title,
                env: args.env,
                worktree,
                harness: args.harness,
                settings: args.settings.apply(ThreadSettings::default()),
                dedup_key: args.key,
            })
            .await?;
        let Response::Child(child) = response else {
            return Err(Error::unexpected("agent.spawn", &response));
        };
        context.print(&child)?;
        Ok(Exit::Success)
    }

    async fn list(context: &Context, args: ListArgs) -> Result<Exit> {
        let response = context
            .request(Request::AgentList {
                parent_id: Context::calling_thread(args.parent, "--parent")?,
            })
            .await?;
        let Response::Children { children } = response else {
            return Err(Error::unexpected("agent.list", &response));
        };
        context.print(children.as_slice())?;
        Ok(Exit::Success)
    }

    async fn show(context: &Context, child: ThreadId) -> Result<Exit> {
        let response = context
            .request(Request::AgentShow {
                child: context.child_ref(child),
            })
            .await?;
        let Response::Child(child) = response else {
            return Err(Error::unexpected("agent.show", &response));
        };
        context.print(&child)?;
        Ok(Exit::Success)
    }

    async fn wait(context: &Context, args: WaitArgs) -> Result<Exit> {
        context
            .wait(
                Request::AgentWait {
                    child: context.child_ref(args.child),
                    timeout_ms: args.timeout.map(|seconds| seconds.saturating_mul(1000)),
                },
                "agent.wait",
            )
            .await
    }

    async fn send(context: &Context, args: SendArgs) -> Result<Exit> {
        let text = args.prompt.join(" ");
        if text.trim().is_empty() {
            return Err(Error::InvalidInput("subagent prompt is empty".into()));
        }
        let response = context
            .request(Request::AgentSend {
                child: context.child_ref(args.child),
                text,
                attachments: Vec::new(),
            })
            .await?;
        let Response::Turn(turn) = response else {
            return Err(Error::unexpected("agent.send", &response));
        };
        context.print(&turn)?;
        Ok(Exit::Success)
    }

    async fn answer(context: &Context, args: AnswerCmdArgs) -> Result<Exit> {
        let (request_id, answer) = args.answer.resolve()?;
        let response = context
            .request(Request::AgentAnswer {
                child: context.child_ref(args.child),
                request_id: request_id.clone(),
                answer,
            })
            .await?;
        context.expect_ok("agent.answer", &response, |out| {
            writeln!(out, "answered {request_id}")
        })
    }

    async fn cancel(context: &Context, child: ThreadId) -> Result<Exit> {
        let response = context
            .request(Request::AgentCancel {
                child: context.child_ref(child.clone()),
            })
            .await?;
        context.expect_ok("agent.cancel", &response, |out| {
            writeln!(out, "cancelled {child}")
        })
    }
}
#[derive(Debug, Args)]
pub struct SpawnArgs {
    /// Parent thread identifier; defaults to `$VIZ_THREAD`, the thread whose
    /// harness runs this command.
    #[arg(long, add = ArgValueCompleter::new(CompletionValue::Thread))]
    parent: Option<ThreadId>,
    /// Optional title.
    #[arg(long)]
    title: Option<String>,
    /// Harness identifier.
    #[arg(long, add = ArgValueCompleter::new(CompletionValue::Harness))]
    harness: Option<String>,
    #[command(flatten)]
    settings: SettingsArgs,
    /// Create a dedicated managed worktree.
    #[arg(long)]
    worktree: bool,
    /// Idempotency key for retrying this spawn.
    #[arg(long = "key")]
    key: Option<String>,
    /// Target environment for the child; local to the connected daemon by
    /// default.
    #[arg(long, add = ArgValueCompleter::new(CompletionValue::Environment))]
    env: Option<String>,
    /// Task prompt.
    prompt: Vec<String>,
}
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Parent thread identifier; defaults to `$VIZ_THREAD`.
    #[arg(long, add = ArgValueCompleter::new(CompletionValue::Thread))]
    parent: Option<ThreadId>,
}
#[derive(Debug, Args)]
pub struct WaitArgs {
    /// Subagent thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    child: ThreadId,
    /// Give up after this many seconds.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
}
#[derive(Debug, Args)]
pub struct SendArgs {
    /// Subagent thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    child: ThreadId,
    /// Follow-up prompt text.
    prompt: Vec<String>,
}
#[derive(Debug, Args)]
pub struct AnswerCmdArgs {
    /// Subagent thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    child: ThreadId,
    #[command(flatten)]
    answer: AnswerArgs,
}
