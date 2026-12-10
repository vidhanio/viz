//! `viz agent`: delegating to subagents, for the agents viz runs.
//!
//! A command that acts as the delegating thread takes it as `--parent`; the
//! rest name a subagent by thread ID. Either way the command reaches the
//! environment that recorded the delegation: the parent's, which an agent's
//! own `viz` connects to, and which reads, answers, and stops the subagent
//! wherever it runs.

use clap::{Args, Subcommand};
use clap_complete::ArgValueCandidates;
use serde::Serialize;
use viz_client::protocol::{
    AnswerChild, CancelChild, ChildThread, DelegateThread, ListChildren, ReadChild,
    ReadChildQuestion, RunId, ThreadId, rpc::ErrorCode,
};
use viz_transcript::present::delegation_status;

use crate::{
    complete,
    context::{Context, Exit, WriteText},
    error::{Error, Result},
    launch::{KeyArgs, PlacementArgs},
    question::{AnswerArgs, Question},
    wait::{Timeout, WaitArgs, Waited},
};

/// `viz agent`: subagents of a thread.
#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Start a subagent on a self-contained task, and print its thread ID.
    /// Wait for or list it to read its result.
    Spawn(Spawn),
    /// List the subagents a thread started.
    List {
        #[command(flatten)]
        parent: Parent,
    },
    /// Show a subagent, its result, and any question it is waiting on.
    Show {
        #[arg(add = ArgValueCandidates::new(complete::subagents))]
        thread: ThreadId,
    },
    /// Wait for a subagent's task to end and print its result. Stops early
    /// on a question; see `viz --help` for exit statuses.
    Wait {
        #[arg(add = ArgValueCandidates::new(complete::subagents))]
        thread: ThreadId,
        #[command(flatten)]
        timeout: Timeout,
    },
    /// Answer the question a subagent is waiting on, as the thread that
    /// delegated it.
    Answer {
        #[command(flatten)]
        parent: Parent,
        #[arg(add = ArgValueCandidates::new(complete::subagents))]
        thread: ThreadId,
        #[command(flatten)]
        answer: AnswerArgs,
    },
    /// Stop a subagent and everything it started.
    Cancel {
        #[arg(add = ArgValueCandidates::new(complete::subagents))]
        thread: ThreadId,
    },
}

/// The delegating thread a command acts as.
#[derive(Debug, Clone, Copy, Args)]
pub struct Parent {
    /// The delegating thread: an agent's own thread ID, from its system
    /// prompt.
    #[arg(id = "parent", long = "parent", add = ArgValueCandidates::new(complete::threads))]
    thread: ThreadId,
}

#[derive(Debug, Args)]
pub struct Spawn {
    /// What the subagent should do. It sees nothing else of this thread.
    #[arg(required = true)]
    text: Vec<String>,
    #[command(flatten)]
    parent: Parent,
    /// A short name for the task.
    #[arg(long)]
    title: Option<String>,
    /// Give the task to this existing subagent instead of starting one.
    #[arg(
        long,
        conflicts_with_all = ["worktree", "local", "harness", "model", "thinking", "env"],
        add = ArgValueCandidates::new(complete::subagents)
    )]
    to: Option<ThreadId>,
    #[command(flatten)]
    placement: PlacementArgs,
    /// Environment to run in.
    #[arg(long, add = ArgValueCandidates::new(complete::environments))]
    env: Option<String>,
    #[command(flatten)]
    key: KeyArgs,
    #[command(flatten)]
    wait: WaitArgs,
}

/// A subagent and the question it is waiting on.
#[derive(Debug, Serialize)]
pub struct Subagent {
    #[serde(flatten)]
    task: ChildThread,
    question: Option<Question>,
}

/// A started task and the key that started it: spawning again with the same
/// key returns this task instead of starting another.
#[derive(Debug, Serialize)]
struct Spawned {
    #[serde(flatten)]
    task: ChildThread,
    key: viz_client::protocol::IdempotencyKey,
}

impl AgentCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Spawn(spawn) => spawn.run(context).await,
            Self::List { parent } => Subagent::list(context, parent).await,
            Self::Show { thread } => {
                let shown = Subagent::read(context, thread).await?;
                context.print(&shown, |out| shown.write_text(out))
            }
            Self::Wait { thread, timeout } => {
                let waited = Waited::for_subagent(context, thread, None, timeout).await;
                Waited::settle(thread, waited)?.print(context)
            }
            Self::Answer {
                parent,
                thread,
                answer,
            } => {
                let task = Subagent::task(context, thread, None).await?;
                let question = Subagent::question(context, &task)
                    .await?
                    .ok_or(Error::NoQuestion(thread))?;
                let answered = context
                    .client
                    .request(&AnswerChild {
                        parent: parent.thread,
                        thread,
                        request: question.id(),
                        answer: answer.answer(&question)?,
                    })
                    .await
                    .map_err(|error| Subagent::missing(context, thread, error))?;
                context.print(&answered, |out| {
                    writeln!(out, "answered {}", answered.request)
                })
            }
            Self::Cancel { thread } => {
                let task = context
                    .client
                    .request(&CancelChild {
                        thread,
                        parent: None,
                    })
                    .await
                    .map_err(|error| Subagent::missing(context, thread, error))?;
                context.print(&task, |out| writeln!(out, "cancelled {}", task.id))
            }
        }
    }
}

impl Spawn {
    async fn run(self, context: &Context) -> Result<Exit> {
        let (thread, environment) = match self.to {
            Some(id) => {
                let task = Subagent::task(context, id, None).await?;
                let thread = task.open_thread().ok_or(Error::NotStarted(id))?;
                (Some(thread), Some(task.environment))
            }
            None => (None, self.env),
        };
        let key = self.key.key();
        let task = context
            .client
            .request(&DelegateThread {
                parent: self.parent.thread,
                text: self.text.join(" "),
                title: self.title,
                environment,
                placement: self.placement.placement(None),
                thread,
                attachments: Vec::new(),
                request_id: Some(key.clone()),
            })
            .await
            .map_err(|error| KeyArgs::unconfirmed(error, &key))?;
        if let Some(timeout) = self.wait.timeout() {
            let waited = Waited::for_subagent(context, task.id, task.run, timeout).await;
            return Waited::settle(task.id, waited)?.print(context);
        }
        let note = Subagent::environment_note(context, &task);
        let spawned = Spawned { task, key };
        context.print(&spawned, |out| {
            // The ID comes first and alone so scripts can read it.
            writeln!(out, "{}", spawned.task.id)?;
            writeln!(
                out,
                "started: {}{note}. `viz agent wait {}` waits for its result.",
                spawned.task.title, spawned.task.id
            )
        })
    }
}

impl Subagent {
    /// Subagent `thread`'s task, for `run` or its latest.
    ///
    /// # Errors
    /// [`Error::NoSubagent`] when this environment did not record it.
    pub async fn task(
        context: &Context,
        thread: ThreadId,
        run: Option<RunId>,
    ) -> Result<ChildThread> {
        context
            .client
            .request(&ReadChild { thread, run })
            .await
            .map_err(|error| Self::missing(context, thread, error))
    }

    /// The question a running task's subagent is waiting on, wherever it
    /// runs.
    pub async fn question(context: &Context, task: &ChildThread) -> Result<Option<Question>> {
        if !task.reachable || !task.started || task.status.is_settled() {
            return Ok(None);
        }
        let asked = context
            .client
            .request(&ReadChildQuestion {
                thread: task.id,
                run: task.run,
            })
            .await?
            .question;
        match asked {
            Some(request) => Ok(Some(Question::hydrate(&context.client, request).await?)),
            None => Ok(None),
        }
    }

    async fn read(context: &Context, thread: ThreadId) -> Result<Self> {
        let task = Self::task(context, thread, None).await?;
        let question = Self::question(context, &task).await?;
        Ok(Self { task, question })
    }

    async fn list(context: &Context, parent: Parent) -> Result<Exit> {
        let tasks = context
            .client
            .request(&ListChildren {
                parent: Some(parent.thread),
            })
            .await?
            .children;
        let mut listed = Vec::with_capacity(tasks.len());
        for task in tasks {
            let question = Self::question(context, &task).await?;
            listed.push(Self { task, question });
        }
        context.print(&listed, |out| {
            if listed.is_empty() {
                writeln!(out, "no subagents")?;
            }
            for shown in &listed {
                writeln!(
                    out,
                    "{}  {:<9}  {}{}",
                    shown.task.id,
                    shown.status(),
                    shown.task.title,
                    Self::environment_note(context, &shown.task)
                )?;
            }
            Ok(())
        })
    }

    /// Classifies a missing delegation record as [`Error::NoSubagent`].
    pub fn missing(context: &Context, thread: ThreadId, error: viz_client::Error) -> Error {
        if let viz_client::Error::Rpc {
            code: ErrorCode::NOT_FOUND,
            ..
        } = error
        {
            Error::NoSubagent {
                thread,
                environment: context.environment.clone(),
            }
        } else {
            error.into()
        }
    }

    const fn status(&self) -> &'static str {
        if self.question.is_some() {
            "question"
        } else {
            delegation_status(self.task.status)
        }
    }

    /// Where a task runs, when not on the connected environment.
    fn environment_note(context: &Context, task: &ChildThread) -> String {
        if task.environment == context.environment {
            String::new()
        } else {
            format!(" (on {})", task.environment)
        }
    }
}

impl WriteText for Subagent {
    fn write_text(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        let task = &self.task;
        writeln!(out, "thread:  {}", task.id)?;
        writeln!(out, "parent:  {}", task.parent)?;
        writeln!(out, "title:   {}", task.title)?;
        writeln!(out, "status:  {}", self.status())?;
        writeln!(out, "env:     {}", task.environment)?;
        if !task.reachable {
            writeln!(out, "         (environment unreachable)")?;
        }
        if let Some(text) = task.result.as_deref().or(task.error.as_deref()) {
            writeln!(out, "\n{text}")?;
        }
        if let Some(question) = &self.question {
            question.write_text(out)?;
        }
        Ok(())
    }
}
