//! `viz thread`: any thread of the selected environment, with what the
//! desktop and terminal clients can do to it.

use std::{future::ready, io};

use clap::{ArgGroup, Args, Subcommand};
use serde::Serialize;
use viz_client::{
    HydrateThreadState as _, Submission,
    protocol::{
        AnswerRequest, Body, CancelWork, ConfigureThread, DeleteDraft, DeleteThread, Draft,
        DraftBody, DraftId, DraftTarget, DraftWritten, Empty, Entry, EntryAnchor, EntryData,
        EntryPage, ForkThread, HarnessRequestId, Launched, ListEntries, ListHarnesses, ListThreads,
        MoveThread, Moved, OptionChange, OptionControl, OptionValue, Patch, Prompt, ReadDraft,
        ReadThreadState, RetrySetup, RunId, SaveDraft, SearchHits, SearchThreads, SendInput,
        StopScope, StopThread, Stopped, ThreadDeleted, ThreadId, ThreadList, ThreadState,
        ThreadUpdated, TriageAction, TriageThread, UpdateThread, WorkItem, WorktreeTarget,
    },
    time::now_ms,
    triage::ThreadTriage as _,
};
use viz_transcript::present::{
    format_session_message_heading, reply, setup_failure_heading, subagent_state_label,
};

use crate::{
    context::{Assignment, Context, Exit, WireName as _, WriteText},
    error::{Error, Result},
    launch::{Accepted, KeyArgs, LaunchArgs},
    operation::{DraftOperation, Leaf, ThreadOperation},
    project::ProjectRef,
    question::{AnswerArgs, Question},
    wait::{Timeout, WaitArgs, Waited},
};

/// `viz thread`.
#[derive(Debug, Subcommand)]
pub enum ThreadCommand {
    /// Start a thread, and print its ID and first run.
    New(NewArgs),
    /// Show a thread's status, checkout, options, and open questions.
    Show { thread: ThreadId },
    /// Send a message, and print the run it became. A busy thread is
    /// steered: its running turn stops at the next safe point and this
    /// message runs next.
    Send(MessageArgs),
    /// Wait until a run ends, or without `--run` until the thread is idle
    /// with no subagent still owed, and print the answer. Stops early on a
    /// question; `viz --help` lists the exit statuses.
    Wait {
        thread: ThreadId,
        /// Wait for this run only.
        #[arg(long)]
        run: Option<RunId>,
        #[command(flatten)]
        timeout: Timeout,
    },
    /// Archive a thread.
    Archive { thread: ThreadId },
    /// Restore an archived thread.
    Unarchive { thread: ThreadId },
    /// Read, save, or discard a thread's unsent draft.
    ///
    /// A thread has one draft, the one its composer shows; every change
    /// names the revision it replaces, so it never overwrites an edit it has
    /// not seen.
    Draft {
        #[command(subcommand)]
        command: DraftOperation,
    },
    /// Answer a question a thread is waiting on, as the user. A delegating
    /// agent answers its subagent with its `agent_answer` tool.
    Answer {
        thread: ThreadId,
        /// The question to answer, when several are open.
        #[arg(long)]
        request: Option<HarnessRequestId>,
        #[command(flatten)]
        answer: AnswerArgs,
    },
    /// Cancel a harness-native subagent session on a thread.
    CancelSubagent {
        thread: ThreadId,
        /// The subagent's ACP session ID.
        session_id: String,
    },
    /// Cancel one terminal the harness runs on a thread, leaving its turn
    /// running. Only terminals the harness lets you cancel are accepted.
    CancelTerminal {
        thread: ThreadId,
        /// The terminal's ACP id.
        id: String,
    },
    /// Cancel one tool call on a thread, leaving its turn running. Only tool
    /// calls the harness lets you cancel are accepted.
    CancelTool {
        thread: ThreadId,
        /// The tool call's ACP id.
        id: String,
    },
    #[command(flatten)]
    Operation(ThreadOperation),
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
    thread: ThreadId,
    /// The message.
    #[arg(required = true)]
    text: Vec<String>,
    #[command(flatten)]
    key: KeyArgs,
    #[command(flatten)]
    wait: WaitArgs,
}

/// Rename a thread, or file it under another project. Its checkout stays
/// where it is; `move` changes that.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("change")
        .required(true)
        .multiple(true)
        .args(["title", "clear_title", "project", "no_project"])
))]
pub struct UpdateArgs {
    thread: ThreadId,
    /// Rename the thread.
    #[arg(long)]
    title: Option<String>,
    /// Let the harness or the latest prompt name it again.
    #[arg(long, conflicts_with = "title")]
    clear_title: bool,
    /// File it under this project (path, name, or ID).
    #[arg(long)]
    project: Option<ProjectRef>,
    /// File it under no project.
    #[arg(long, conflicts_with = "project")]
    no_project: bool,
}

/// Move an idle thread to another checkout of its project's repository,
/// where its conversation continues.
#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("destination")
        .required(true)
        .args(["local", "worktree", "new_worktree"])
))]
pub struct MoveArgs {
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
            Self::Show { thread } => Self::show(context, thread).await,
            Self::Send(message) => message.run(context).await,
            Self::Wait {
                thread,
                run,
                timeout,
            } => {
                let waited = Waited::for_thread(context, thread, run, timeout).await;
                Waited::settle(thread, waited)?.print(context)
            }
            Self::Archive { thread } => {
                Self::triage(context, thread, TriageAction::Archive, "archived").await
            }
            Self::Unarchive { thread } => {
                Self::triage(context, thread, TriageAction::Unarchive, "restored").await
            }
            Self::Draft { command } => command.run(context).await,
            Self::Answer {
                thread,
                request,
                answer,
            } => Self::answer(context, thread, request, answer).await,
            Self::CancelSubagent { thread, session_id } => {
                Self::cancel_work(context, thread, WorkItem::Subagent { session_id }).await
            }
            Self::CancelTerminal { thread, id } => {
                Self::cancel_work(context, thread, WorkItem::Terminal { id }).await
            }
            Self::CancelTool { thread, id } => {
                Self::cancel_work(context, thread, WorkItem::ToolCall { id }).await
            }
            Self::Operation(operation) => operation.run(context).await,
        }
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

/// What `viz thread configure` queued: a harness to relaunch under, if any,
/// and option changes in order.
#[derive(Debug, Serialize)]
struct Configured {
    harness: Option<String>,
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
            let branch = viz_transcript::present::worktree_branch(worktree);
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
        for option in &state.options {
            let choices: Vec<_> = option
                .choices()
                .iter()
                .map(|choice| choice.value.as_str())
                .collect();
            write!(
                out,
                "option:   {}={}",
                option.id,
                option.value().wire_name()
            )?;
            match &option.control {
                OptionControl::Select { .. } => writeln!(out, "  ({})", choices.join(", "))?,
                OptionControl::Boolean { .. } => writeln!(out, "  (true, false)")?,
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
            EntryData::Prompt { prompt, .. } => {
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
            EntryData::Reply { quote, text, .. } => {
                writeln!(out, "\n{}", reply(quote, text))
            }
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

impl Leaf for RetrySetup {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(*args))
    }

    fn present(Self { thread }: Self, _: Self, _: Empty, context: &Context) -> Result<Exit> {
        context.print(&thread, |out| writeln!(out, "retrying setup of {thread}"))
    }
}

impl Leaf for ForkThread {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: Launched, context: &Context) -> Result<Exit> {
        context.print(&response, |out| writeln!(out, "{}", response.thread))
    }
}

impl Leaf for DeleteThread {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(*args))
    }

    fn present(
        Self { thread, .. }: Self,
        _: Self,
        response: ThreadDeleted,
        context: &Context,
    ) -> Result<Exit> {
        let exit = match &response {
            ThreadDeleted::Kept | ThreadDeleted::Removed { .. } => Exit::Success,
            ThreadDeleted::RemovalFailed { .. } => Exit::Partial,
        };
        let deleted = Of {
            thread,
            result: response,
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
}

/// List threads, those needing attention first.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// List archived threads instead.
    #[arg(long)]
    archived: bool,
    /// Only threads in this project (path, name, or ID).
    #[arg(long)]
    project: Option<ProjectRef>,
    /// At most this many.
    #[arg(short = 'n', long, default_value_t = 30)]
    limit: usize,
}

impl Leaf for ListThreads {
    type Args = ListArgs;

    async fn params(args: &ListArgs, context: &Context) -> Result<Self> {
        Ok(Self {
            archived: Some(args.archived),
            project: ProjectRef::optional_path(args.project.clone(), &context.client).await?,
        })
    }

    fn present(args: ListArgs, _: Self, response: ThreadList, context: &Context) -> Result<Exit> {
        let mut threads = response.threads;
        threads.sort_by_key(viz_client::protocol::ThreadSummary::triage_order);
        threads.truncate(args.limit);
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
}

/// Print a thread's recent conversation.
#[derive(Debug, Args)]
pub struct ReadArgs {
    thread: ThreadId,
    /// At most this many entries.
    #[arg(short = 'n', long, default_value_t = 50)]
    limit: u16,
    /// Include tool calls and thinking.
    #[arg(short, long)]
    verbose: bool,
}

impl Leaf for ListEntries {
    type Args = ReadArgs;

    fn params(args: &ReadArgs, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(Self {
            thread: args.thread,
            anchor: EntryAnchor::Latest,
            limit: Some(args.limit),
        }))
    }

    fn present(args: ReadArgs, _: Self, response: EntryPage, context: &Context) -> Result<Exit> {
        let transcript = Transcript {
            entries: response.entries,
            verbose: args.verbose,
        };
        context.print(&transcript.entries, |out| transcript.write_text(out))
    }
}

/// Stop the running turn, moving any pending input into the thread's draft.
#[derive(Debug, Args)]
pub struct StopArgs {
    thread: ThreadId,
    /// Also cancel queued runs and stop the thread's subagents.
    #[arg(long, conflicts_with = "run")]
    all: bool,
    /// Stop only this run, running or queued.
    #[arg(long)]
    run: Option<RunId>,
}

impl Leaf for StopThread {
    type Args = StopArgs;

    fn params(args: &StopArgs, _: &Context) -> impl Future<Output = Result<Self>> {
        let scope = match (args.all, args.run) {
            (true, _) => StopScope::All,
            (false, Some(run)) => StopScope::Run { run },
            (false, None) => StopScope::Turn,
        };
        ready(Ok(Self {
            thread: args.thread,
            scope,
        }))
    }

    fn present(
        _: StopArgs,
        Self { thread, .. }: Self,
        response: Stopped,
        context: &Context,
    ) -> Result<Exit> {
        let stopped = Of {
            thread,
            result: response,
        };
        context.print(&stopped, |out| writeln!(out, "stopped {thread}"))
    }
}

impl Leaf for UpdateThread {
    type Args = UpdateArgs;

    async fn params(args: &UpdateArgs, context: &Context) -> Result<Self> {
        let title = match (&args.title, args.clear_title) {
            (Some(title), _) => Patch::Set(title.clone()),
            (None, true) => Patch::Clear,
            (None, false) => Patch::Keep,
        };
        let project = match (&args.project, args.no_project) {
            (Some(project), _) => Patch::Set(project.path(&context.client).await?),
            (None, true) => Patch::Clear,
            (None, false) => Patch::Keep,
        };
        Ok(Self {
            thread: args.thread,
            title,
            project,
        })
    }

    fn present(
        _: UpdateArgs,
        Self { thread, .. }: Self,
        response: ThreadUpdated,
        context: &Context,
    ) -> Result<Exit> {
        let updated = Of {
            thread,
            result: response,
        };
        context.print(&updated, |out| {
            let project = updated.result.project.as_deref().unwrap_or("no project");
            writeln!(out, "{thread}: {} ({project})", updated.result.title)
        })
    }
}

impl Leaf for MoveThread {
    type Args = MoveArgs;

    fn params(args: &MoveArgs, _: &Context) -> impl Future<Output = Result<Self>> {
        let worktree = match (&args.worktree, args.local) {
            (Some(path), _) => WorktreeTarget::Existing { path: path.clone() },
            (None, true) => WorktreeTarget::Local,
            (None, false) => WorktreeTarget::New {
                base: args.base.clone(),
                branch: args.branch.clone(),
            },
        };
        ready(Ok(Self {
            thread: args.thread,
            worktree,
        }))
    }

    fn present(
        _: MoveArgs,
        Self { thread, .. }: Self,
        response: Moved,
        context: &Context,
    ) -> Result<Exit> {
        let moved = Of {
            thread,
            result: response,
        };
        context.print(&moved, |out| {
            writeln!(out, "moved {thread} to {}", moved.result.cwd)
        })
    }
}

/// Set harness options in order, such as `model=…`; `viz thread show` lists
/// them. With `--harness`, the thread continues in a new session of that
/// harness, launched with the given options.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("change").required(true).multiple(true).args(["harness", "settings"])))]
pub struct ConfigureArgs {
    thread: ThreadId,
    /// Harness to continue under.
    #[arg(long)]
    harness: Option<String>,
    /// `option=value`.
    #[arg(value_parser = Assignment::parse)]
    settings: Vec<Assignment>,
}

impl Leaf for ConfigureThread {
    type Args = ConfigureArgs;

    /// Reads each value as the kind its option takes on this thread, or on
    /// the harness it switches to.
    async fn params(args: &ConfigureArgs, context: &Context) -> Result<Self> {
        let thread = args.thread;
        let (on, options) = if let Some(harness) = &args.harness {
            let options = context
                .client
                .request(&ListHarnesses {})
                .await?
                .harnesses
                .into_iter()
                .find(|listed| listed.id == *harness)
                .map(|listed| listed.options)
                .unwrap_or_default();
            (format!("harness {harness}"), options)
        } else {
            let state = context
                .client
                .request(&ReadThreadState { thread })
                .await?
                .state;
            (format!("thread {thread}"), state.options)
        };
        let mut changes = Vec::with_capacity(args.settings.len());
        for Assignment { name, value } in args.settings.iter().cloned() {
            let Some(option) = options.iter().find(|option| option.id == name) else {
                let available: Vec<_> = options.iter().map(|option| option.id.as_str()).collect();
                return Err(Error::NoOption {
                    on,
                    option: name,
                    available: available.join(", "),
                });
            };
            let value = match &option.control {
                OptionControl::Select { .. } => OptionValue::Select(value),
                OptionControl::Boolean { .. } => match value.parse() {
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
        Ok(Self {
            thread,
            harness: args.harness.clone(),
            changes,
        })
    }

    fn present(
        _: ConfigureArgs,
        Self {
            thread,
            harness,
            changes,
        }: Self,
        _: Empty,
        context: &Context,
    ) -> Result<Exit> {
        let configured = Of {
            thread,
            result: Configured { harness, changes },
        };
        context.print(&configured, |out| writeln!(out, "configured {thread}"))
    }
}

/// Search every thread's transcript.
#[derive(Debug, Args)]
pub struct SearchArgs {
    #[arg(required = true)]
    query: Vec<String>,
    /// At most this many matches.
    #[arg(short = 'n', long, default_value_t = 20)]
    limit: u16,
}

impl Leaf for SearchThreads {
    type Args = SearchArgs;

    fn params(args: &SearchArgs, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(Self {
            query: args.query.join(" "),
            limit: Some(args.limit),
        }))
    }

    fn present(_: SearchArgs, _: Self, response: SearchHits, context: &Context) -> Result<Exit> {
        let hits = response.hits;
        context.print(&hits, |out| {
            for hit in &hits {
                writeln!(out, "{}  {}", hit.thread, hit.snippet)?;
            }
            Ok(())
        })
    }
}

/// Print a thread's draft and its revision.
#[derive(Debug, Args)]
pub struct DraftReadArgs {
    thread: ThreadId,
}

impl Leaf for ReadDraft {
    type Args = DraftReadArgs;

    fn params(args: &DraftReadArgs, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(Self {
            draft: DraftId::for_thread(args.thread),
        }))
    }

    fn present(
        _: DraftReadArgs,
        _: Self,
        response: Option<DraftBody>,
        context: &Context,
    ) -> Result<Exit> {
        context.print(&response, |out| match &response {
            Some(draft) => writeln!(
                out,
                "revision {}\n{}",
                draft.revision,
                draft.prompt.display_text()
            ),
            None => writeln!(out, "no draft"),
        })
    }
}

/// Save a thread's draft. Without `--revision` the thread must have no
/// draft; with it, the draft must still be at that revision.
#[derive(Debug, Args)]
pub struct DraftSetArgs {
    thread: ThreadId,
    #[arg(required = true)]
    text: Vec<String>,
    /// The revision `viz thread draft read` printed.
    #[arg(long)]
    revision: Option<u64>,
}

impl Leaf for SaveDraft {
    type Args = DraftSetArgs;

    fn params(args: &DraftSetArgs, _: &Context) -> impl Future<Output = Result<Self>> {
        let thread = args.thread;
        ready(Ok(Self {
            draft: Draft {
                id: DraftId::for_thread(thread),
                target: DraftTarget::Thread { thread },
                prompt: Prompt::new(args.text.join(" ")),
                updated_at: now_ms(),
            },
            expected_revision: args.revision,
        }))
    }

    fn present(
        args: DraftSetArgs,
        _: Self,
        response: DraftWritten,
        context: &Context,
    ) -> Result<Exit> {
        print_written(context, args.thread, response)
    }
}

/// Discard a thread's draft, if it is still at `--revision`.
#[derive(Debug, Args)]
pub struct DraftClearArgs {
    thread: ThreadId,
    /// The revision `viz thread draft read` printed.
    #[arg(long)]
    revision: u64,
}

impl Leaf for DeleteDraft {
    type Args = DraftClearArgs;

    fn params(args: &DraftClearArgs, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(Self {
            draft: DraftId::for_thread(args.thread),
            expected_revision: args.revision,
        }))
    }

    fn present(
        args: DraftClearArgs,
        _: Self,
        response: DraftWritten,
        context: &Context,
    ) -> Result<Exit> {
        print_written(context, args.thread, response)
    }
}

/// Prints what a draft save or discard did; a conflict exits with
/// [`Exit::Conflict`].
fn print_written(context: &Context, thread: ThreadId, written: DraftWritten) -> Result<Exit> {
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
