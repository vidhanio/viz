//! Starting threads and sending them prompts: the flags that place a new
//! thread, and submitting under an idempotency key that makes a retry safe.

use clap::Args;
use clap_complete::ArgValueCandidates;
use serde::Serialize;
use viz_client::{
    Submission, SubmissionOutcome, placement,
    placement::LaunchSettings,
    protocol::{IdempotencyKey, ListProjects, Placement, Prompt, RunId, ThreadId, WorktreeTarget},
};

use crate::{
    complete,
    context::{Context, Exit},
    error::{Error, Result},
    wait::{WaitArgs, Waited},
};

/// Which checkout a new thread runs in. Neither flag inherits the project's
/// default.
#[derive(Debug, Clone, Copy, Default, Args)]
pub struct CheckoutArgs {
    /// Run in a new Git worktree on a new branch, isolating its changes.
    #[arg(short, long)]
    worktree: bool,
    /// Run in the project's own checkout, even when the project defaults to
    /// new worktrees.
    #[arg(long, conflicts_with = "worktree")]
    local: bool,
}

impl CheckoutArgs {
    /// The checkout the flags ask for; `None` uses the project's default.
    pub fn target(self) -> Option<WorktreeTarget> {
        if self.worktree {
            Some(WorktreeTarget::New {
                base: None,
                branch: None,
            })
        } else {
            self.local.then_some(WorktreeTarget::Local)
        }
    }
}

/// The harness, model, and checkout of a new thread.
#[derive(Debug, Clone, Default, Args)]
pub struct PlacementArgs {
    /// Harness to run.
    #[arg(long, add = ArgValueCandidates::new(complete::harnesses))]
    harness: Option<String>,
    /// Model to use.
    #[arg(long, add = ArgValueCandidates::new(complete::models))]
    model: Option<String>,
    /// Thinking level.
    #[arg(long)]
    thinking: Option<String>,
    #[command(flatten)]
    checkout: CheckoutArgs,
}

impl PlacementArgs {
    /// Where a new thread runs, in `project` or the server's default.
    pub fn placement(self, project: Option<String>) -> Placement {
        Placement {
            project,
            worktree: self.checkout.target(),
            harness: self.harness,
            model: self.model,
            thinking: self.thinking,
        }
    }
}

/// Where a new thread runs: its project, harness, model, and checkout.
#[derive(Debug, Clone, Default, Args)]
pub struct LaunchArgs {
    /// Run in this registered project (path, name, or ID), or register this
    /// directory. Defaults to the project containing the current directory.
    #[arg(long, add = ArgValueCandidates::new(complete::projects))]
    project: Option<String>,
    #[command(flatten)]
    placement: PlacementArgs,
}

impl LaunchArgs {
    /// The settings the terminal client starts new threads with.
    pub fn settings(self) -> LaunchSettings {
        let placement = self.placement.placement(self.project);
        LaunchSettings {
            project: placement.project,
            harness: placement.harness,
            model: placement.model,
            thinking: placement.thinking,
            worktree: placement.worktree,
            ..LaunchSettings::default()
        }
    }

    /// The project a new thread runs in, and whether it must be registered
    /// first: the one `--project` names, else the one containing the current
    /// directory.
    pub async fn project(&self, context: &Context) -> Result<(Option<String>, bool)> {
        let cwd = std::env::current_dir()
            .map_err(|source| Error::Read("the current directory", source))?;
        let projects = context.client.request(&ListProjects {}).await?.projects;
        Ok(placement::resolve(
            &projects,
            &cwd,
            self.project.as_deref(),
            context.same_host,
        ))
    }

    /// Launching a new thread for `prompt`, placed in `project`.
    pub fn submission(
        self,
        (project, register): (Option<String>, bool),
        prompt: Option<Prompt>,
        title: Option<String>,
    ) -> Submission {
        let mut settings = self.settings();
        settings.title = title;
        let mut launch = settings.launch(prompt);
        launch.placement.project = project;
        Submission::Launch {
            launch: Box::new(launch),
            register,
        }
    }
}

/// The caller's idempotency key for work it starts.
#[derive(Debug, Clone, Default, Args)]
pub struct KeyArgs {
    /// Idempotency key: repeating the command with the same key returns what
    /// the first attempt started instead of starting it again. Generated when
    /// omitted, and printed with the result.
    #[arg(long, value_parser = |key: &str| IdempotencyKey::try_from(key.to_owned()))]
    key: Option<IdempotencyKey>,
}

impl KeyArgs {
    /// The given key, or a new one.
    pub fn key(self) -> IdempotencyKey {
        self.key.unwrap_or_else(IdempotencyKey::generate)
    }

    /// A lost reply means the work may have started: retrying under `key`
    /// is the safe way to find out.
    pub fn unconfirmed(error: viz_client::Error, key: &IdempotencyKey) -> Error {
        if let viz_client::Error::Closed(_) = error {
            Error::Unconfirmed { key: key.clone() }
        } else {
            error.into()
        }
    }
}

/// Work the server accepted, and the key that names it: repeating the
/// command with `--key` returns the same thread and run.
#[derive(Debug, Serialize)]
pub struct Accepted {
    pub thread: ThreadId,
    /// The run the prompt became; `None` for a thread launched without one.
    pub run: Option<RunId>,
    pub key: IdempotencyKey,
}

impl Accepted {
    /// Submits a launch, or a send to `thread`, once under `key`.
    ///
    /// # Errors
    /// [`Error::Rejected`] when the server refused it, and
    /// [`Error::Unconfirmed`] when it may or may not have run.
    pub async fn submit(
        context: &Context,
        submission: Submission,
        key: IdempotencyKey,
    ) -> Result<Self> {
        let sent_to = match &submission {
            Submission::Send(input) => Some(input.thread),
            Submission::Launch { .. } => None,
        };
        let outcome = submission.submit(&context.client, key.clone(), &[]).await;
        match (outcome, sent_to) {
            (SubmissionOutcome::Created(launched), _) => Ok(Self {
                thread: launched.thread,
                run: launched.run,
                key,
            }),
            (SubmissionOutcome::Sent(sent), Some(thread)) => Ok(Self {
                thread,
                run: Some(sent.run),
                key,
            }),
            (SubmissionOutcome::Rejected(detail), _) => Err(Error::Rejected(detail)),
            (SubmissionOutcome::Unknown | SubmissionOutcome::Sent(_), _) => {
                Err(Error::Unconfirmed { key })
            }
        }
    }

    /// Waits for the accepted run with `--wait`, else prints the accepted
    /// IDs: the thread's alone on the first line, for scripts.
    pub async fn print_or_wait(self, context: &Context, wait: WaitArgs) -> Result<Exit> {
        if let Some(timeout) = wait.timeout() {
            let waited = Waited::for_thread(context, self.thread, self.run, timeout).await;
            return Waited::settle(self.thread, waited)?.print(context);
        }
        context.print(&self, |out| {
            writeln!(out, "{}", self.thread)?;
            match self.run {
                Some(run) => writeln!(out, "run {run} queued; key {}", self.key),
                None => writeln!(out, "idle; key {}", self.key),
            }
        })
    }
}

/// Which thread a prompt goes to: one named, the latest here, or a new one
/// the launch flags place.
#[derive(Debug, Default, Args)]
pub struct TargetArgs {
    /// Continue the most recent thread in this directory's project.
    #[arg(short = 'c', long = "continue", conflicts_with = "thread")]
    pub resume_latest: bool,
    /// Open this thread.
    #[arg(long, add = ArgValueCandidates::new(complete::threads))]
    pub thread: Option<ThreadId>,
    #[command(flatten)]
    pub launch: LaunchArgs,
}
