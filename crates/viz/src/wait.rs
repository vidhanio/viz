//! Waiting for work to end, and how each wait ended.
//!
//! Three waits follow different things. A run wait (`viz thread wait --run`,
//! `send --wait`) follows one run. An idle wait (`viz thread wait`) lasts
//! until the thread has no run open and no subagent still owed, so it also
//! covers the run a steering input became. A subagent wait (`viz agent wait`)
//! follows a delegated task's run across steering, wherever it runs.
//!
//! Every wait ends in one [`Outcome`], printed as `{"thread", "run",
//! "outcome", ...}` with `--json`, and exits with the matching status.

use std::{io::Write as _, time::Duration};

use clap::Args;
use serde::Serialize;
use tokio::time::Instant;
use viz_client::protocol::{
    ChildThread, HarnessRequestId, RunId, RunState, RunStatus, ThreadId, WaitChild, WaitEnd,
    WaitThread, WaitUntil,
};

use crate::{
    agent::Subagent,
    context::{Context, Exit},
    error::Result,
    question::Question,
};

/// The longest one server wait lasts; a longer wait repeats it.
const SERVER_WAIT: Duration = Duration::from_secs(120);

/// How long a wait command waits.
#[derive(Debug, Clone, Copy, Default, Args)]
pub struct Timeout {
    /// Give up after this many seconds.
    #[arg(long = "timeout", value_name = "SECONDS")]
    seconds: Option<u64>,
}

impl Timeout {
    fn deadline(self) -> Option<Instant> {
        self.seconds
            .map(|seconds| Instant::now() + Duration::from_secs(seconds))
    }
}

/// `--wait` on a command that starts work.
#[derive(Debug, Clone, Copy, Default, Args)]
pub struct WaitArgs {
    /// Wait for the result and print it.
    #[arg(long)]
    wait: bool,
    /// With `--wait`, give up after this many seconds.
    #[arg(long = "timeout", value_name = "SECONDS", requires = "wait")]
    seconds: Option<u64>,
}

impl WaitArgs {
    /// How long to wait, or `None` without `--wait`.
    pub const fn timeout(self) -> Option<Timeout> {
        if self.wait {
            Some(Timeout {
                seconds: self.seconds,
            })
        } else {
            None
        }
    }
}

/// Who answers the questions a wait can stop on.
#[derive(Debug, Clone, Copy)]
enum Answerer {
    /// The user, through `viz thread answer`.
    User,
    /// The delegating thread's agent, through `viz agent answer`.
    Parent(ThreadId),
}

/// How a wait ended.
#[derive(Debug, Serialize)]
pub struct Waited {
    thread: ThreadId,
    /// The run waited for, or the thread's latest.
    run: Option<RunId>,
    #[serde(flatten)]
    outcome: Outcome,
    #[serde(skip)]
    answerer: Answerer,
}

#[derive(Debug, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    /// The run completed; `answer` is its final message.
    Completed {
        answer: String,
    },
    /// The thread is idle and has never run.
    Idle,
    Failed {
        error: Option<String>,
    },
    Cancelled,
    /// The server stopped while the run was under way.
    Interrupted {
        error: Option<String>,
    },
    /// Work is waiting on question `request`; answering it continues it.
    Question {
        request: HarnessRequestId,
        message: String,
    },
    TimedOut,
    /// The thread or subagent does not exist where the wait looked.
    NotFound {
        error: String,
    },
    /// The server or the selected environment could not be reached.
    Unreachable {
        error: String,
    },
}

impl Waited {
    /// Waits for `run`, or without one for `thread` to go idle, across
    /// server restarts.
    pub async fn for_thread(
        context: &Context,
        thread: ThreadId,
        run: Option<RunId>,
        timeout: Timeout,
    ) -> Result<Self> {
        let deadline = timeout.deadline();
        let mut context = context.clone();
        loop {
            let Some(slice) = Self::slice(deadline) else {
                return Ok(Self::new(thread, run, Outcome::TimedOut));
            };
            let waited = context
                .request_across_restart(&WaitThread {
                    thread,
                    run,
                    until: WaitUntil::DoneOrQuestion,
                    timeout_ms: Some(slice),
                })
                .await?;
            match (waited.end, waited.run) {
                (WaitEnd::Done, None) => return Ok(Self::new(thread, None, Outcome::Idle)),
                (WaitEnd::Done, Some(ended)) => {
                    if let Some(outcome) = Outcome::settled(ended.state) {
                        return Ok(Self::new(thread, Some(ended.id), outcome));
                    }
                }
                (WaitEnd::Question(request), _) => {
                    let question = Question::hydrate(&context.client, request).await?;
                    return Ok(Self::asked(thread, Answerer::User, &question));
                }
                (WaitEnd::TimedOut, _) => {}
            }
        }
    }

    /// Waits for subagent `thread`'s task, following its run from `run`
    /// across steering and server restarts.
    pub async fn for_subagent(
        context: &Context,
        thread: ThreadId,
        mut run: Option<RunId>,
        timeout: Timeout,
    ) -> Result<Self> {
        let deadline = timeout.deadline();
        let mut context = context.clone();
        loop {
            let Some(slice) = Self::slice(deadline) else {
                return Ok(Self::new(thread, run, Outcome::TimedOut));
            };
            let waited = context
                .request_across_restart(&WaitChild {
                    thread,
                    run,
                    timeout_ms: Some(slice),
                })
                .await
                .map_err(|error| Subagent::missing(&context, thread, error))?;
            let task = waited.task;
            run = task.run;
            let answerer = Answerer::Parent(task.parent);
            match waited.end {
                WaitEnd::Done => {
                    if let Some(outcome) = Outcome::of_task(&task) {
                        return Ok(Self {
                            thread,
                            run,
                            outcome,
                            answerer,
                        });
                    }
                }
                // The question arrives with its body read in full.
                WaitEnd::Question(_) => {
                    if let Some(question) = Subagent::question(&context, &task).await? {
                        return Ok(Self::asked(thread, answerer, &question));
                    }
                }
                WaitEnd::TimedOut => {}
            }
        }
    }

    /// The milliseconds the next server wait may last, or `None` once the
    /// deadline has passed.
    fn slice(deadline: Option<Instant>) -> Option<u64> {
        let slice = deadline.map_or(SERVER_WAIT, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(SERVER_WAIT)
        });
        (!slice.is_zero()).then(|| u64::try_from(slice.as_millis()).unwrap_or(u64::MAX))
    }

    /// The outcome a failed wait still has for scripts: its target missing,
    /// or its server unreachable. Other errors stay errors.
    pub fn settle(thread: ThreadId, waited: Result<Self>) -> Result<Self> {
        let error = match waited {
            Ok(waited) => return Ok(waited),
            Err(error) => error,
        };
        let message = viz_client::report(&error);
        match error.exit() {
            Exit::NotFound => Ok(Self::new(
                thread,
                None,
                Outcome::NotFound { error: message },
            )),
            Exit::Unreachable => Ok(Self::new(
                thread,
                None,
                Outcome::Unreachable { error: message },
            )),
            Exit::Success
            | Exit::Failure
            | Exit::Failed
            | Exit::Cancelled
            | Exit::Interrupted
            | Exit::Question
            | Exit::TimedOut
            | Exit::Conflict
            | Exit::Partial => Err(error),
        }
    }

    /// Prints the outcome, and returns the matching exit status. Text puts
    /// an answer on stdout and anything else on stderr; `--json` puts every
    /// outcome on stdout.
    pub fn print(&self, context: &Context) -> Result<Exit> {
        let exit = self.outcome.exit();
        if context.json || exit == Exit::Success {
            context.print(self, |out| writeln!(out, "{}", self.describe()))?;
        } else {
            writeln!(std::io::stderr().lock(), "{}", self.describe())?;
        }
        Ok(exit)
    }

    const fn new(thread: ThreadId, run: Option<RunId>, outcome: Outcome) -> Self {
        Self {
            thread,
            run,
            outcome,
            answerer: Answerer::User,
        }
    }

    fn asked(thread: ThreadId, answerer: Answerer, question: &Question) -> Self {
        Self {
            thread,
            run: Some(question.request().run),
            outcome: Outcome::Question {
                request: question.id(),
                message: question.message().to_owned(),
            },
            answerer,
        }
    }

    /// One line for people, with the command that answers a question.
    fn describe(&self) -> String {
        let thread = self.thread;
        match &self.outcome {
            Outcome::Completed { answer } => answer.clone(),
            Outcome::Idle => format!("thread {thread} has not run"),
            Outcome::Failed { error: Some(error) } => format!("thread {thread} failed: {error}"),
            Outcome::Failed { error: None } => format!("thread {thread} failed"),
            Outcome::Cancelled => format!("thread {thread} was cancelled"),
            Outcome::Interrupted { error: Some(error) } => {
                format!("thread {thread} was interrupted: {error}")
            }
            Outcome::Interrupted { error: None } => format!("thread {thread} was interrupted"),
            Outcome::Question { request, message } => {
                let command = match self.answerer {
                    Answerer::User => format!("viz thread answer {thread} --request {request}"),
                    Answerer::Parent(parent) => {
                        format!("viz agent answer --parent {parent} {thread}")
                    }
                };
                format!(
                    "thread {thread} is waiting on question {request}: {message}\n\
                     Answer it with `{command} <answer>`"
                )
            }
            Outcome::TimedOut => format!("thread {thread} is still running"),
            Outcome::NotFound { error } | Outcome::Unreachable { error } => error.clone(),
        }
    }
}

impl Outcome {
    /// How a run ended, or `None` while it is open.
    fn settled(state: RunState) -> Option<Self> {
        match state {
            RunState::Completed { answer } => Some(Self::Completed {
                answer: answer.unwrap_or_default(),
            }),
            RunState::Failed { error } => Some(Self::Failed { error }),
            RunState::Interrupted { error } => Some(Self::Interrupted { error }),
            RunState::Cancelled => Some(Self::Cancelled),
            RunState::Queued | RunState::Running => None,
        }
    }

    /// How a subagent's task ended, or `None` while it is open.
    fn of_task(task: &ChildThread) -> Option<Self> {
        match task.status {
            RunStatus::Completed => Some(Self::Completed {
                answer: task.result.clone().unwrap_or_default(),
            }),
            RunStatus::Failed => Some(Self::Failed {
                error: task.error.clone(),
            }),
            RunStatus::Interrupted => Some(Self::Interrupted {
                error: task.error.clone(),
            }),
            RunStatus::Cancelled => Some(Self::Cancelled),
            RunStatus::Queued | RunStatus::Running => None,
        }
    }

    const fn exit(&self) -> Exit {
        match self {
            Self::Completed { .. } | Self::Idle => Exit::Success,
            Self::Failed { .. } => Exit::Failed,
            Self::Cancelled => Exit::Cancelled,
            Self::Interrupted { .. } => Exit::Interrupted,
            Self::Question { .. } => Exit::Question,
            Self::TimedOut => Exit::TimedOut,
            Self::NotFound { .. } => Exit::NotFound,
            Self::Unreachable { .. } => Exit::Unreachable,
        }
    }
}
