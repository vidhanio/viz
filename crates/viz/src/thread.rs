//! `viz thread`: any thread of the selected environment, with what the
//! desktop and terminal clients can do to it.

use std::io;

use clap::{ArgGroup, Args, Subcommand};
use clap_complete::ArgValueCandidates;
use serde::Serialize;
use viz_client::{
    HydrateThreadState as _, Submission,
    protocol::{
        AnswerRequest, Body, CancelWork, ConfigureThread, DeleteDraft, DeleteThread, Draft,
        DraftId, DraftTarget, DraftWritten, Entry, EntryAnchor, EntryData, ForkThread,
        HarnessRequestId, ListEntries, ListThreads, MoveThread, OptionChange, OptionKind,
        OptionValue, Patch, Prompt, ReadDraft, ReadThreadState, RetrySetup, RunId, SaveDraft,
        SearchThreads, SendInput, StopScope, StopThread, ThreadDeleted, ThreadId, ThreadState,
        TriageAction, TriageThread, UpdateThread, WorkItem, WorktreeTarget,
    },
    time::now_ms,
    triage::ThreadTriage as _,
};
use viz_transcript::present::{
    format_session_message_heading, setup_failure_heading, subagent_state_label,
};

use crate::{
    complete,
    context::{Assignment, Context, Exit, WireName as _, WriteText},
    error::{Error, Result},
    launch::{Accepted, KeyArgs, LaunchArgs},
    project::ProjectRef,
    question::{AnswerArgs, Question},
    wait::{Timeout, WaitArgs, Waited},
};

/// `viz thread`.
#[derive(Debug, Subcommand)]
pub enum ThreadCommand {
    /// Start a thread, and print its ID and first run.
    New(NewArgs),
    /// List threads, those needing attention first.
    List {
        /// List archived threads instead.
        #[arg(long)]
        archived: bool,
        /// Only threads in this project (path, name, or ID).
        #[arg(long, add = ArgValueCandidates::new(complete::projects))]
        project: Option<ProjectRef>,
        /// At most this many.
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
    },
    /// Show a thread's status, checkout, options, and open questions.
    Show {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Print a thread's recent conversation.
    Read {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// At most this many entries.
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: u16,
        /// Include tool calls and thinking.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Send a message, and print the run it became. A busy thread is
    /// steered: its running turn stops at the next safe point and this
    /// message runs next.
    Send(MessageArgs),
    /// Wait until a run ends, or without `--run` until the thread is idle
    /// with no subagent still owed, and print the answer. Stops early on a
    /// question; `viz --help` lists the exit statuses.
    Wait {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// Wait for this run only.
        #[arg(long)]
        run: Option<RunId>,
        #[command(flatten)]
        timeout: Timeout,
    },
    /// Stop the running turn, moving any pending input into the thread's
    /// draft.
    Stop {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// Also cancel queued runs and stop the thread's subagents.
        #[arg(long, conflicts_with = "run")]
        all: bool,
        /// Stop only this run, running or queued.
        #[arg(long)]
        run: Option<RunId>,
    },
    /// Rename a thread, or file it under another project. Its checkout
    /// stays where it is; `move` changes that.
    Update(UpdateArgs),
    /// Archive a thread.
    Archive {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Restore an archived thread.
    Unarchive {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Delete a thread and its history.
    Delete {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// Also remove the clean worktree viz created for it, when no other
        /// thread uses it. Its branch is kept.
        #[arg(long)]
        remove_worktree: bool,
    },
    /// Move an idle thread to another checkout of its project's repository,
    /// where its conversation continues.
    Move(MoveArgs),
    /// Set harness options in order, such as `model=…`; `viz thread show`
    /// lists them.
    Configure {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// `option=value`.
        #[arg(required = true, value_parser = Assignment::parse)]
        settings: Vec<Assignment>,
    },
    /// Search every thread's transcript.
    Search {
        #[arg(required = true)]
        query: Vec<String>,
        /// At most this many matches.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u16,
    },
    /// Read, save, or discard a thread's unsent draft.
    Draft {
        #[command(subcommand)]
        command: DraftCommand,
    },
    /// Answer a question a thread is waiting on, as the user. A delegating
    /// agent answers its subagent with `viz agent answer`.
    Answer {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// The question to answer, when several are open.
        #[arg(long)]
        request: Option<HarnessRequestId>,
        #[command(flatten)]
        answer: AnswerArgs,
    },
    /// Retry opening a thread's ACP session after setup failed.
    RetrySetup {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Fork a thread into a new thread with a copy of its conversation history.
    Fork {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// Optional title for the forked thread.
        #[arg(long)]
        title: Option<String>,
    },
    /// Cancel a harness-native subagent session on a thread.
    CancelSubagent {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// The subagent's ACP session ID.
        session_id: String,
    },
    /// Cancel one terminal the harness runs on a thread, leaving its turn
    /// running. Only terminals the harness lets you cancel are accepted.
    CancelTerminal {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// The terminal's ACP id.
        id: String,
    },
    /// Cancel one tool call on a thread, leaving its turn running. Only tool
    /// calls the harness lets you cancel are accepted.
    CancelTool {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// The tool call's ACP id.
        id: String,
    },
}

#[derive(Debug, Args)]
pub struct NewArgs {
    /// The first prompt; omit it to start an idle thread.
    text: Vec<String>,
    /// A title; defaults to one from the first prompt.
    #[arg(long)]
    title: Option<String>,
    /// Additional absolute workspace directory to expose to the harness.
    /// Repeatable.
    #[arg(long = "add-dir", value_name = "PATH")]
    add_dir: Vec<String>,
    #[command(flatten)]
    launch: LaunchArgs,
    #[command(flatten)]
    key: KeyArgs,
    #[command(flatten)]
    wait: WaitArgs,
}

#[derive(Debug, Args)]
pub struct MessageArgs {
    #[arg(add = ArgValueCandidates::new(complete::threads))]
    thread: ThreadId,
    /// The message.
    #[arg(required = true)]
    text: Vec<String>,
    #[command(flatten)]
    key: KeyArgs,
    #[command(flatten)]
    wait: WaitArgs,
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("change")
        .required(true)
        .multiple(true)
        .args(["title", "clear_title", "project", "no_project"])
))]
pub struct UpdateArgs {
    #[arg(add = ArgValueCandidates::new(complete::threads))]
    thread: ThreadId,
    /// Rename the thread.
    #[arg(long)]
    title: Option<String>,
    /// Let the harness or the latest prompt name it again.
    #[arg(long, conflicts_with = "title")]
    clear_title: bool,
    /// File it under this project (path, name, or ID).
    #[arg(long, add = ArgValueCandidates::new(complete::projects))]
    project: Option<ProjectRef>,
    /// File it under no project.
    #[arg(long, conflicts_with = "project")]
    no_project: bool,
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("destination")
        .required(true)
        .args(["local", "worktree", "new_worktree"])
))]
pub struct MoveArgs {
    #[arg(add = ArgValueCandidates::new(complete::threads))]
    thread: ThreadId,
    /// To the project's own checkout.
    #[arg(long)]
    local: bool,
    /// To this existing worktree of the project's repository.
    #[arg(long, value_name = "PATH")]
    worktree: Option<String>,
    /// To a new worktree on a new branch.
    #[arg(long)]
    new_worktree: bool,
    /// With `--new-worktree`, the branch, remote-tracking branch, or commit
    /// to start from.
    #[arg(long, requires = "new_worktree")]
    base: Option<String>,
    /// With `--new-worktree`, the new branch's name.
    #[arg(long, requires = "new_worktree")]
    branch: Option<String>,
}

/// `viz thread draft`. A thread has one draft, the one its composer shows;
/// every change names the revision it replaces, so it never overwrites an
/// edit it has not seen.
#[derive(Debug, Subcommand)]
pub enum DraftCommand {
    /// Print a thread's draft and its revision.
    Read {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Save a thread's draft. Without `--revision` the thread must have no
    /// draft; with it, the draft must still be at that revision.
    Set {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        #[arg(required = true)]
        text: Vec<String>,
        /// The revision `viz thread draft read` printed.
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Discard a thread's draft, if it is still at `--revision`.
    Clear {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// The revision `viz thread draft read` printed.
        #[arg(long)]
        revision: u64,
    },
}

/// A result about one thread, as `--json` prints it: the thread's ID beside
/// the result's own fields.
#[derive(Debug, Serialize)]
struct Of<T> {
    thread: ThreadId,
    #[serde(flatten)]
    result: T,
}

/// A thread's state with its open questions, as `viz thread show` prints it.
#[derive(Debug, Serialize)]
struct Shown {
    thread: ThreadId,
    #[serde(flatten)]
    state: ThreadState,
    #[serde(skip)]
    questions: Vec<Question>,
}

/// Transcript entries, as `viz thread read` prints them.
struct Transcript {
    entries: Vec<Entry>,
    verbose: bool,
}

impl ThreadCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::New(new) => new.run(context).await,
            Self::List {
                archived,
                project,
                limit,
            } => Self::list(context, archived, project, limit).await,
            Self::Show { thread } => Self::show(context, thread).await,
            Self::Read {
                thread,
                limit,
                verbose,
            } => Self::read(context, thread, limit, verbose).await,
            Self::Send(message) => message.run(context).await,
            Self::Wait {
                thread,
                run,
                timeout,
            } => {
                let waited = Waited::for_thread(context, thread, run, timeout).await;
                Waited::settle(thread, waited)?.print(context)
            }
            Self::Stop { thread, all, run } => Self::stop(context, thread, all, run).await,
            Self::Update(update) => update.run(context).await,
            Self::Archive { thread } => {
                Self::triage(context, thread, TriageAction::Archive, "archived").await
            }
            Self::Unarchive { thread } => {
                Self::triage(context, thread, TriageAction::Unarchive, "restored").await
            }
            Self::Delete {
                thread,
                remove_worktree,
            } => Self::delete(context, thread, remove_worktree).await,
            Self::Move(destination) => destination.run(context).await,
            Self::Configure { thread, settings } => {
                Self::configure(context, thread, settings).await
            }
            Self::Search { query, limit } => Self::search(context, query.join(" "), limit).await,
            Self::Draft { command } => command.run(context).await,
            Self::Answer {
                thread,
                request,
                answer,
            } => Self::answer(context, thread, request, answer).await,
            Self::RetrySetup { thread } => Self::retry_setup(context, thread).await,
            Self::Fork { thread, title } => Self::fork(context, thread, title).await,
            Self::CancelSubagent { thread, session_id } => {
                Self::cancel_work(context, thread, WorkItem::Subagent { session_id }).await
            }
            Self::CancelTerminal { thread, id } => {
                Self::cancel_work(context, thread, WorkItem::Terminal { id }).await
            }
            Self::CancelTool { thread, id } => {
                Self::cancel_work(context, thread, WorkItem::ToolCall { id }).await
            }
        }
    }

    async fn retry_setup(context: &Context, thread: ThreadId) -> Result<Exit> {
        context.client.request(&RetrySetup { thread }).await?;
        context.print(&thread, |out| writeln!(out, "retrying setup of {thread}"))
    }

    async fn fork(context: &Context, thread: ThreadId, title: Option<String>) -> Result<Exit> {
        let launched = context
            .client
            .request(&ForkThread { thread, title })
            .await?;
        context.print(&launched, |out| writeln!(out, "{}", launched.thread))
    }

    async fn cancel_work(context: &Context, thread: ThreadId, item: WorkItem) -> Result<Exit> {
        context
            .client
            .request(&CancelWork {
                thread,
                item: item.clone(),
            })
            .await?;
        let result = Of {
            thread,
            result: item,
        };
        context.print(&result, |out| {
            let (kind, id) = match &result.result {
                WorkItem::Subagent { session_id } => ("subagent", session_id),
                WorkItem::Terminal { id } => ("terminal", id),
                WorkItem::ToolCall { id } => ("tool call", id),
            };
            writeln!(out, "cancelled {kind} {id} on {thread}")
        })
    }

    async fn list(
        context: &Context,
        archived: bool,
        project: Option<ProjectRef>,
        limit: usize,
    ) -> Result<Exit> {
        let mut threads = context
            .client
            .request(&ListThreads {
                archived: Some(archived),
                project: ProjectRef::optional_path(project, &context.client).await?,
            })
            .await?
            .threads;
        threads.sort_by_key(viz_client::protocol::ThreadSummary::triage_order);
        threads.truncate(limit);
        context.print(&threads, |out| {
            for thread in &threads {
                let title = if thread.title.is_empty() {
                    "Untitled"
                } else {
                    &thread.title
                };
                write!(
                    out,
                    "{}  {:<7}  {title}",
                    thread.id,
                    thread.status.wire_name()
                )?;
                match thread.parent {
                    Some(parent) => writeln!(out, "  (child of {parent})")?,
                    None => writeln!(out)?,
                }
            }
            Ok(())
        })
    }

    async fn show(context: &Context, thread: ThreadId) -> Result<Exit> {
        let mut state = context
            .client
            .request(&ReadThreadState { thread })
            .await?
            .state;
        state.hydrate_thread_state(&context.client, thread).await?;
        let questions =
            Question::pending(&context.client, std::mem::take(&mut state.requests)).await?;
        state.requests = questions
            .iter()
            .map(|question| question.request().clone())
            .collect();
        let shown = Shown {
            thread,
            state,
            questions,
        };
        context.print(&shown, |out| shown.write_text(out))
    }

    async fn read(context: &Context, thread: ThreadId, limit: u16, verbose: bool) -> Result<Exit> {
        let entries = context
            .client
            .request(&ListEntries {
                thread,
                anchor: EntryAnchor::Latest,
                limit: Some(limit),
            })
            .await?
            .entries;
        let transcript = Transcript { entries, verbose };
        context.print(&transcript.entries, |out| transcript.write_text(out))
    }

    async fn stop(
        context: &Context,
        thread: ThreadId,
        all: bool,
        run: Option<RunId>,
    ) -> Result<Exit> {
        let scope = match (all, run) {
            (true, _) => StopScope::All,
            (false, Some(run)) => StopScope::Run { run },
            (false, None) => StopScope::Turn,
        };
        let stopped = context
            .client
            .request(&StopThread { thread, scope })
            .await?;
        let stopped = Of {
            thread,
            result: stopped,
        };
        context.print(&stopped, |out| writeln!(out, "stopped {thread}"))
    }

    async fn triage(
        context: &Context,
        thread: ThreadId,
        action: TriageAction,
        done: &str,
    ) -> Result<Exit> {
        let triaged = context
            .client
            .request(&TriageThread { thread, action })
            .await?;
        let triaged = Of {
            thread,
            result: triaged,
        };
        context.print(&triaged, |out| writeln!(out, "{done} {thread}"))
    }

    async fn delete(context: &Context, thread: ThreadId, remove_worktree: bool) -> Result<Exit> {
        let deleted = context
            .client
            .request(&DeleteThread {
                thread,
                remove_worktree,
            })
            .await?;
        let exit = match &deleted {
            ThreadDeleted::Kept | ThreadDeleted::Removed { .. } => Exit::Success,
            ThreadDeleted::RemovalFailed { .. } => Exit::Partial,
        };
        let deleted = Of {
            thread,
            result: deleted,
        };
        context.print(&deleted, |out| match &deleted.result {
            ThreadDeleted::Kept => writeln!(out, "deleted {thread}"),
            ThreadDeleted::Removed { path } => {
                writeln!(out, "deleted {thread} and removed its worktree {path}")
            }
            ThreadDeleted::RemovalFailed { path, error } => writeln!(
                out,
                "deleted {thread}, but its worktree {path} remains: {error}\n\
                 Remove it with `viz project remove-worktree {path}`"
            ),
        })?;
        Ok(exit)
    }

    async fn configure(
        context: &Context,
        thread: ThreadId,
        settings: Vec<Assignment>,
    ) -> Result<Exit> {
        let state = context
            .client
            .request(&ReadThreadState { thread })
            .await?
            .state;
        let mut changes = Vec::with_capacity(settings.len());
        for Assignment { name, value } in settings {
            let Some(option) = state.options.iter().find(|option| option.id == name) else {
                let available: Vec<_> = state
                    .options
                    .iter()
                    .map(|option| option.id.as_str())
                    .collect();
                return Err(Error::NoOption {
                    thread,
                    option: name,
                    available: available.join(", "),
                });
            };
            let value = match option.kind {
                OptionKind::Select => OptionValue::Select(value),
                OptionKind::Boolean => match value.parse() {
                    Ok(on) => OptionValue::Boolean(on),
                    Err(_) => {
                        return Err(Error::NotBoolean {
                            option: name,
                            value,
                        });
                    }
                },
            };
            changes.push(OptionChange {
                option: name,
                value,
            });
        }
        context
            .client
            .request(&ConfigureThread {
                thread,
                changes: changes.clone(),
            })
            .await?;
        let configured = Of {
            thread,
            result: Configured { changes },
        };
        context.print(&configured, |out| writeln!(out, "configured {thread}"))
    }

    async fn search(context: &Context, query: String, limit: u16) -> Result<Exit> {
        let hits = context
            .client
            .request(&SearchThreads {
                query,
                limit: Some(limit),
            })
            .await?
            .hits;
        context.print(&hits, |out| {
            for hit in &hits {
                writeln!(out, "{}  {}", hit.thread, hit.snippet)?;
            }
            Ok(())
        })
    }

    async fn answer(
        context: &Context,
        thread: ThreadId,
        request: Option<HarnessRequestId>,
        answer: AnswerArgs,
    ) -> Result<Exit> {
        let open = Question::open(&context.client, thread).await?;
        let question = Question::choose(open, thread, request)?;
        let answered = context
            .client
            .request(&AnswerRequest {
                thread,
                request: question.id(),
                answer: answer.answer(&question)?,
                on_behalf_of: None,
            })
            .await?;
        context.print(&answered, |out| {
            writeln!(out, "answered {}", answered.request)
        })
    }
}

/// The changes `viz thread configure` applied, in order.
#[derive(Debug, Serialize)]
struct Configured {
    changes: Vec<OptionChange>,
}

impl NewArgs {
    async fn run(self, context: &Context) -> Result<Exit> {
        let project = self.launch.project(context).await?;
        let text = self.text.join(" ");
        let prompt = (!text.trim().is_empty()).then(|| Prompt::new(text));
        let mut submission = self.launch.submission(project, prompt, self.title);
        if let Submission::Launch { launch, .. } = &mut submission {
            launch.additional_directories = self.add_dir;
        }
        let accepted = Accepted::submit(context, submission, self.key.key()).await?;
        accepted.print_or_wait(context, self.wait).await
    }
}

impl MessageArgs {
    async fn run(self, context: &Context) -> Result<Exit> {
        let submission = Submission::Send(SendInput {
            thread: self.thread,
            prompt: Some(Prompt::new(self.text.join(" "))),
            request_id: None,
        });
        let accepted = Accepted::submit(context, submission, self.key.key()).await?;
        accepted.print_or_wait(context, self.wait).await
    }
}

impl UpdateArgs {
    async fn run(self, context: &Context) -> Result<Exit> {
        let title = match (self.title, self.clear_title) {
            (Some(title), _) => Patch::Set(title),
            (None, true) => Patch::Clear,
            (None, false) => Patch::Keep,
        };
        let project = match (self.project, self.no_project) {
            (Some(project), _) => Patch::Set(project.path(&context.client).await?),
            (None, true) => Patch::Clear,
            (None, false) => Patch::Keep,
        };
        let thread = self.thread;
        let updated = context
            .client
            .request(&UpdateThread {
                thread,
                title,
                project,
            })
            .await?;
        let updated = Of {
            thread,
            result: updated,
        };
        context.print(&updated, |out| {
            let project = updated.result.project.as_deref().unwrap_or("no project");
            writeln!(out, "{thread}: {} ({project})", updated.result.title)
        })
    }
}

impl MoveArgs {
    async fn run(self, context: &Context) -> Result<Exit> {
        let thread = self.thread;
        let worktree = match (self.worktree, self.local) {
            (Some(path), _) => WorktreeTarget::Existing { path },
            (None, true) => WorktreeTarget::Local,
            (None, false) => WorktreeTarget::New {
                base: self.base,
                branch: self.branch,
            },
        };
        let moved = context
            .client
            .request(&MoveThread { thread, worktree })
            .await?;
        let moved = Of {
            thread,
            result: moved,
        };
        context.print(&moved, |out| {
            writeln!(out, "moved {thread} to {}", moved.result.cwd)
        })
    }
}

impl DraftCommand {
    async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Read { thread } => {
                let draft = context
                    .client
                    .request(&ReadDraft {
                        draft: DraftId::for_thread(thread),
                    })
                    .await?;
                context.print(&draft, |out| match &draft {
                    Some(draft) => writeln!(
                        out,
                        "revision {}\n{}",
                        draft.revision,
                        draft.prompt.display_text()
                    ),
                    None => writeln!(out, "no draft"),
                })
            }
            Self::Set {
                thread,
                text,
                revision,
            } => {
                let draft = Draft {
                    id: DraftId::for_thread(thread),
                    target: DraftTarget::Thread { thread },
                    prompt: Prompt::new(text.join(" ")),
                    updated_at: now_ms(),
                };
                let written = context
                    .client
                    .request(&SaveDraft {
                        draft,
                        expected_revision: revision,
                    })
                    .await?;
                Self::written(context, thread, written)
            }
            Self::Clear { thread, revision } => {
                let written = context
                    .client
                    .request(&DeleteDraft {
                        draft: DraftId::for_thread(thread),
                        expected_revision: revision,
                    })
                    .await?;
                Self::written(context, thread, written)
            }
        }
    }

    /// Prints what a save or discard did; a conflict exits with
    /// [`Exit::Conflict`].
    fn written(context: &Context, thread: ThreadId, written: DraftWritten) -> Result<Exit> {
        let exit = match written {
            DraftWritten::Saved { .. } | DraftWritten::Deleted => Exit::Success,
            DraftWritten::Conflict { .. } => Exit::Conflict,
        };
        let written = Of {
            thread,
            result: written,
        };
        context.print(&written, |out| match written.result {
            DraftWritten::Saved { revision } => writeln!(out, "saved revision {revision}"),
            DraftWritten::Deleted => writeln!(out, "discarded the draft"),
            DraftWritten::Conflict {
                revision: Some(revision),
            } => writeln!(
                out,
                "the draft is at revision {revision}; read it again before changing it"
            ),
            DraftWritten::Conflict { revision: None } => {
                writeln!(out, "the thread has no draft")
            }
        })?;
        Ok(exit)
    }
}

impl WriteText for Shown {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let state = &self.state;
        writeln!(out, "thread:   {}", self.thread)?;
        writeln!(out, "status:   {}", state.status.wire_name())?;
        writeln!(out, "harness:  {}", state.harness)?;
        if let Some(project) = &state.project {
            writeln!(out, "project:  {project}")?;
        }
        if let Some(worktree) = &state.worktree {
            let branch = worktree.branch.as_deref().unwrap_or("detached");
            writeln!(out, "worktree: {} ({branch})", worktree.path)?;
        }
        writeln!(out, "cwd:      {}", state.cwd)?;
        for dir in &state.additional_directories {
            writeln!(out, "add-dir:  {dir}")?;
        }
        if let Some(failure) = &state.setup_failure {
            let heading = setup_failure_heading(failure.reason);
            writeln!(out, "setup:    {heading}: {}", failure.detail)?;
        }
        if let Some(capacity) = &state.capacity {
            writeln!(out, "queued:   quota group {} is full", capacity.group)?;
        }
        for option in &state.options {
            let choices: Vec<_> = option
                .choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect();
            write!(out, "option:   {}={}", option.id, option.value.wire_name())?;
            match option.kind {
                OptionKind::Select => writeln!(out, "  ({})", choices.join(", "))?,
                OptionKind::Boolean => writeln!(out, "  (true, false)")?,
            }
        }
        for subagent in &state.subagents {
            write!(out, "subagent: {}", subagent.session_id)?;
            if let Some(title) = subagent
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
            {
                write!(out, "  {title}")?;
            }
            if let Some(state) = subagent.state.as_ref() {
                write!(out, "  [{}]", subagent_state_label(state))?;
            }
            if subagent.can_cancel {
                write!(out, "  (cancellable)")?;
            }
            writeln!(out)?;
        }
        for question in &self.questions {
            question.write_text(out)?;
        }
        Ok(())
    }
}

impl WriteText for Transcript {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        for entry in &self.entries {
            self.write_entry(out, &entry.data)?;
        }
        Ok(())
    }
}

impl Transcript {
    fn write_entry(&self, out: &mut dyn io::Write, data: &EntryData) -> io::Result<()> {
        match data {
            EntryData::Prompt { prompt } => {
                writeln!(out, "\n> {}\n", prompt.display_text().trim())
            }
            EntryData::Transcript(entry) => self.write_body(out, &entry.body),
            EntryData::TaskResult { text, outcome, .. } => {
                let title = outcome
                    .as_ref()
                    .map_or("a subagent", |outcome| &outcome.title);
                writeln!(out, "\n[result from {title}] {}", text.trim())
            }
            EntryData::Run(end) => match &end.error {
                Some(error) => writeln!(out, "\n[failed] {error}"),
                None => writeln!(out),
            },
            EntryData::Continued => writeln!(out, "\n[continued]"),
            EntryData::Resumed => writeln!(out, "\n[resumed]"),
            EntryData::ToolUpdate { .. } => Ok(()),
        }
    }

    fn write_body(&self, out: &mut dyn io::Write, body: &Body) -> io::Result<()> {
        match body {
            Body::Text(segment) => write!(out, "{}", segment.text),
            Body::Compaction(_) => writeln!(out, "\n[context compacted]"),
            Body::SessionMessage(message) => {
                let heading = format_session_message_heading(message, &[]);
                writeln!(out, "\n[{heading}] {}", message.text.trim())
            }
            Body::Thought(segment) if self.verbose => {
                writeln!(out, "[thinking] {}", segment.text.trim())
            }
            Body::Tool(call) if self.verbose => writeln!(out, "\n[tool] {}", call.title),
            Body::Plan(_) if self.verbose => writeln!(out, "\n[plan]"),
            Body::Media(_) if self.verbose => writeln!(out, "\n[media]"),
            Body::Thought(_) | Body::Tool(_) | Body::Plan(_) | Body::Media(_) => Ok(()),
        }
    }
}
