//! Commands that manage threads and subagents, for users and for agents that
//! viz runs. An agent's shell has `VIZ_THREAD` set, so `viz agent` acts for
//! its own thread without being told which one.

use std::{
    io::{self, Write as _},
    time::Duration,
};

use clap::{Args, Subcommand};
use clap_complete::ArgValueCandidates;
use serde::Serialize;
use viz_client::{
    Client, HydrateThreadState,
    protocol::{
        AnswerChild, AnswerRequest, CancelChild, ChildThread, DelegateThread, EntryAnchor,
        EntryData, FormValue, HarnessRequestId, IdempotencyKey, ListChildren, ListEntries,
        ListEnvironments, ListHarnesses, ListProjects, ListThreads, Placement, Prompt, ReadChild,
        ReadChildQuestion, ReadThreadState, ReleaseQueue, RequestAnswer, RequestBody, RequestState,
        RetrySetup, RunRequest, RunState, RunStatus, SendInput, StopScope, StopThread, ThreadId,
        WaitThread, question_fields,
    },
};
use viz_transcript::present::{delegation_status, setup_failure_heading};

use crate::{
    complete,
    error::{AnswerError, Error, Result, RunError},
};

/// The thread an agent runs for, set in its harness's environment.
pub const THREAD_ENV: &str = "VIZ_THREAD";

/// Output format shared by every command.
#[derive(Debug, Clone, Copy, Default, Args)]
pub struct Output {
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
}

/// `viz agent`: subagents of the current thread.
#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Start a subagent on a self-contained task, and print its thread id. Wait
    /// for or list it to read its result.
    Spawn(Spawn),
    /// List the subagents a thread started.
    List(Parent),
    /// Show a subagent, its result, and any question it is waiting on.
    Show {
        #[arg(add = ArgValueCandidates::new(complete::subagents))]
        thread: ThreadId,
    },
    /// Wait for a subagent to finish and print its result.
    Wait {
        #[arg(add = ArgValueCandidates::new(complete::subagents))]
        thread: ThreadId,
        /// Give up after this many seconds.
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Answer the question a subagent is waiting on.
    Answer {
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

#[derive(Debug, Args)]
pub struct Parent {
    /// The delegating thread. Defaults to `$VIZ_THREAD`.
    #[arg(long, env = THREAD_ENV, add = ArgValueCandidates::new(complete::threads))]
    parent: Option<ThreadId>,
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
        conflicts_with_all = ["worktree", "local", "harness", "model", "env"],
        add = ArgValueCandidates::new(complete::subagents)
    )]
    to: Option<ThreadId>,
    /// Run in a new Git worktree, isolating its changes.
    #[arg(short, long)]
    worktree: bool,
    /// Run in the project's own checkout, rather than this thread's or the
    /// project's default.
    #[arg(long, conflicts_with = "worktree")]
    local: bool,
    /// Harness to run.
    #[arg(long, add = ArgValueCandidates::new(complete::harnesses))]
    harness: Option<String>,
    /// Model to use.
    #[arg(long, add = ArgValueCandidates::new(complete::models))]
    model: Option<String>,
    /// Thinking level.
    #[arg(long)]
    thinking: Option<String>,
    /// Environment to run in.
    #[arg(long, add = ArgValueCandidates::new(complete::environments))]
    env: Option<String>,
    /// Wait for the result and print it.
    #[arg(long)]
    wait: bool,
    /// Idempotency key: a retry with the same key returns the same child
    /// thread.
    #[arg(long, value_parser = |key: &str| IdempotencyKey::try_from(key.to_owned()))]
    key: Option<IdempotencyKey>,
}

/// `viz thread`: any thread on this environment.
#[derive(Debug, Subcommand)]
pub enum ThreadCommand {
    /// List threads, newest first.
    List {
        /// List archived threads instead.
        #[arg(long)]
        archived: bool,
        /// Only threads in this project path.
        #[arg(long, add = ArgValueCandidates::new(complete::project_paths))]
        project: Option<String>,
        /// At most this many.
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
    },
    /// Show a thread's status and any question it is waiting on.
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
    /// Send a message, queued behind any current turn.
    Send {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        #[arg(required = true)]
        text: Vec<String>,
        /// Wait for the answer and print it.
        #[arg(long)]
        wait: bool,
    },
    /// Wait for a thread's current turn and print its answer.
    Wait {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Stop the current turn. Queued messages stay until the next one.
    Stop {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        /// Also drop queued messages.
        #[arg(long)]
        all: bool,
    },
    /// Retry opening a thread's ACP session after setup failed.
    RetrySetup {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Run a queue held by an interrupt instead of waiting for the next
    /// message.
    ReleaseQueue {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
    },
    /// Answer the question a thread is waiting on.
    Answer {
        #[arg(add = ArgValueCandidates::new(complete::threads))]
        thread: ThreadId,
        #[command(flatten)]
        answer: AnswerArgs,
    },
}

#[derive(Debug, Args)]
pub struct AnswerArgs {
    /// The answer, for a question with one field.
    text: Vec<String>,
    /// Answer a named field: `--field name=value`. Repeatable.
    #[arg(long = "field", value_parser = parse_field)]
    fields: Vec<(String, String)>,
    /// Decline to answer.
    #[arg(long, conflicts_with_all = ["text", "fields"])]
    decline: bool,
}

fn parse_field(text: &str) -> Result<(String, String), String> {
    text.split_once('=')
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .ok_or_else(|| "expected name=value".to_owned())
}

/// `viz agent …`
pub async fn agent(
    client: &Client,
    environment: &str,
    command: AgentCommand,
    out: Output,
) -> Result<()> {
    match command {
        AgentCommand::Spawn(spawn) => self::spawn(client, environment, spawn, out).await,
        AgentCommand::List(parent) => {
            let tasks = client
                .request(&ListChildren {
                    parent: parent.parent,
                })
                .await?
                .children;
            let mut listed = Vec::with_capacity(tasks.len());
            for task in &tasks {
                listed.push(Shown {
                    task,
                    question: child_question(client, task).await?,
                });
            }
            out.print(&listed, |w| {
                if listed.is_empty() {
                    writeln!(w, "no subagents")?;
                }
                for Shown { task, question } in &listed {
                    let status = if question.is_some() {
                        "question"
                    } else {
                        delegation_status(task.status)
                    };
                    writeln!(
                        w,
                        "{}  {status:<9}  {}{}",
                        task.id,
                        task.title,
                        environment_note(environment, task)
                    )?;
                }
                Ok(())
            })
        }
        AgentCommand::Show { thread: task } => {
            let task = find_child(client, task).await?;
            let question = child_question(client, &task).await?;
            out.print(
                &Shown {
                    task: &task,
                    question: question.clone(),
                },
                |w| {
                    write_child(w, &task)?;
                    if let Some(question) = &question {
                        write_question(w, question)?;
                    }
                    Ok(())
                },
            )
        }
        AgentCommand::Wait {
            thread: task,
            timeout,
        } => {
            let task = wait_child(client, task, None, timeout.map(Duration::from_secs)).await?;
            out.print(&task, |w| write_result(w, &task))
        }
        AgentCommand::Answer {
            thread: task,
            answer,
        } => {
            let task = find_child(client, task).await?;
            let question = child_question(client, &task)
                .await?
                .ok_or(Error::ChildHasNoQuestion(task.id))?;
            let answered = client
                .request(&AnswerChild {
                    thread: task.id,
                    request: question.id,
                    answer: build_answer(&question, answer)?,
                })
                .await?;
            out.print(&answered, |w| writeln!(w, "answered"))
        }
        AgentCommand::Cancel { thread: task } => {
            let task = client
                .request(&CancelChild {
                    thread: task,
                    parent: None,
                })
                .await?;
            out.print(&task, |w| writeln!(w, "cancelled {}", task.id))
        }
    }
}

async fn spawn(client: &Client, server_environment: &str, spawn: Spawn, out: Output) -> Result<()> {
    let parent = spawn.parent.parent.ok_or(Error::NoParent)?;
    let (thread, environment) = match spawn.to {
        Some(id) => {
            let task = find_child(client, id).await?;
            let thread = task.open_thread().ok_or(Error::NotStarted(id))?;
            (Some(thread), Some(task.environment))
        }
        None => (None, spawn.env),
    };
    let task = client
        .request(&DelegateThread {
            parent,
            text: spawn.text.join(" "),
            title: spawn.title,
            environment,
            placement: Placement {
                project: None,
                worktree: crate::checkout(spawn.worktree, spawn.local),
                harness: spawn.harness,
                model: spawn.model,
                thinking: spawn.thinking,
            },
            thread,
            attachments: Vec::new(),
            request_id: spawn.key,
        })
        .await?;
    let task = if spawn.wait {
        wait_child(client, task.id, task.run, None).await?
    } else {
        task
    };
    out.print(&task, |w| {
        // The id comes first and alone so scripts and the desktop can read it.
        writeln!(w, "{}", task.id)?;
        if spawn.wait {
            write_result(w, &task)
        } else {
            writeln!(
                w,
                "started: {}{}. `viz agent wait {}` waits for its result.",
                task.title,
                environment_note(server_environment, &task),
                task.id
            )
        }
    })
}

/// A task and the question its child is waiting on.
#[derive(Serialize)]
struct Shown<'a> {
    #[serde(flatten)]
    task: &'a ChildThread,
    question: Option<RunRequest>,
}

/// `viz thread …`
pub async fn thread(client: &Client, command: ThreadCommand, out: Output) -> Result<()> {
    match command {
        ThreadCommand::List {
            archived,
            project,
            limit,
        } => list_threads(client, archived, project, limit, out).await,
        ThreadCommand::Show { thread } => show_thread(client, thread, out).await,
        ThreadCommand::Read {
            thread,
            limit,
            verbose,
        } => {
            let page = client
                .request(&ListEntries {
                    thread,
                    anchor: EntryAnchor::Latest,
                    limit: Some(limit),
                })
                .await?;
            out.print(&page.entries, |w| {
                for entry in &page.entries {
                    write_entry(w, &entry.data, verbose)?;
                }
                Ok(())
            })
        }
        ThreadCommand::Send { thread, text, wait } => {
            let run = client
                .request(&SendInput {
                    thread,
                    prompt: Some(Prompt::new(text.join(" "))),
                    request_id: None,
                })
                .await?
                .run;
            if wait {
                let answer = wait_run(client, thread, Some(run)).await?;
                out.print(&answer, |w| writeln!(w, "{answer}"))
            } else {
                out.print(&run, |w| writeln!(w, "queued {run}"))
            }
        }
        ThreadCommand::Wait { thread } => {
            let answer = wait_run(client, thread, None).await?;
            out.print(&answer, |w| writeln!(w, "{answer}"))
        }
        ThreadCommand::Stop { thread, all } => {
            client
                .request(&StopThread {
                    thread,
                    scope: if all { StopScope::All } else { StopScope::Turn },
                    request_id: None,
                })
                .await?;
            out.print(&thread, |w| writeln!(w, "stopped {thread}"))
        }
        ThreadCommand::RetrySetup { thread } => {
            client.request(&RetrySetup { thread }).await?;
            out.print(&thread, |w| writeln!(w, "retrying setup {thread}"))
        }
        ThreadCommand::ReleaseQueue { thread } => {
            client.request(&ReleaseQueue { thread }).await?;
            out.print(&thread, |w| writeln!(w, "released queue {thread}"))
        }
        ThreadCommand::Answer { thread, answer } => {
            answer_thread(client, thread, answer, out).await
        }
    }
}

async fn show_thread(client: &Client, thread: ThreadId, out: Output) -> Result<()> {
    let mut state = client.request(&ReadThreadState { thread }).await?.state;
    state.hydrate_thread_state(client, thread).await?;
    for request in &mut state.requests {
        hydrate_question(client, request).await?;
    }
    out.print(&state, |w| {
        writeln!(w, "thread:  {thread}")?;
        writeln!(
            w,
            "status:  {}",
            format!("{:?}", state.status).to_lowercase()
        )?;
        writeln!(w, "harness: {}", state.harness)?;
        writeln!(w, "cwd:     {}", state.cwd)?;
        if let Some(failure) = &state.setup_failure {
            writeln!(
                w,
                "setup:   {}: {}",
                setup_failure_heading(failure.reason),
                failure.detail
            )?;
        }
        if state.held {
            writeln!(
                w,
                "queue:   held until the next message or `viz thread release-queue`"
            )?;
        }
        for request in pending(&state.requests) {
            write_question(w, request)?;
        }
        Ok(())
    })
}

async fn list_threads(
    client: &Client,
    archived: bool,
    project: Option<String>,
    limit: usize,
    out: Output,
) -> Result<()> {
    let mut threads = client
        .request(&ListThreads {
            archived: Some(archived),
            project,
        })
        .await?
        .threads;
    threads.truncate(limit);
    out.print(&threads, |w| {
        for thread in &threads {
            let parent = thread
                .parent
                .map(|parent| format!("  (child of {parent})"))
                .unwrap_or_default();
            writeln!(
                w,
                "{}  {:<7}  {}{parent}",
                thread.id,
                format!("{:?}", thread.status).to_lowercase(),
                if thread.title.is_empty() {
                    "Untitled"
                } else {
                    &thread.title
                },
            )?;
        }
        Ok(())
    })
}

/// `viz harness list`, `viz env list`, `viz project list`.
pub async fn list(client: &Client, what: ListWhat, out: Output) -> Result<()> {
    match what {
        ListWhat::Harnesses => {
            let harnesses = client.request(&ListHarnesses {}).await?.harnesses;
            out.print(&harnesses, |w| {
                for harness in &harnesses {
                    let default = if harness.default { "  (default)" } else { "" };
                    writeln!(w, "{:<16} {}{default}", harness.id, harness.name)?;
                    for option in &harness.options {
                        let choices: Vec<_> = option
                            .choices
                            .iter()
                            .map(|choice| choice.value.as_str())
                            .collect();
                        if !choices.is_empty() {
                            writeln!(w, "    {}: {}", option.id, choices.join(", "))?;
                        }
                    }
                }
                Ok(())
            })
        }
        ListWhat::Environments => {
            let environments = client.request(&ListEnvironments {}).await?.environments;
            out.print(&environments, |w| {
                for environment in &environments {
                    writeln!(
                        w,
                        "{:<16} {}",
                        environment.id,
                        format!("{:?}", environment.status).to_lowercase()
                    )?;
                }
                Ok(())
            })
        }
        ListWhat::Projects => {
            let projects = client.request(&ListProjects {}).await?.projects;
            out.print(&projects, |w| {
                for project in &projects {
                    writeln!(w, "{:<20} {}", project.name, project.path)?;
                }
                Ok(())
            })
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ListWhat {
    Harnesses,
    Environments,
    Projects,
}

impl Output {
    fn print<T: Serialize + ?Sized>(
        self,
        value: &T,
        text: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>,
    ) -> Result<()> {
        let mut out = io::stdout().lock();
        if self.json {
            serde_json::to_writer_pretty(&mut out, value)?;
            writeln!(out)?;
        } else {
            text(&mut out)?;
        }
        Ok(())
    }
}

async fn find_child(client: &Client, id: ThreadId) -> Result<ChildThread> {
    Ok(client
        .request(&ReadChild {
            thread: id,
            run: None,
        })
        .await?)
}

/// Follows the selected run once the child's server acknowledges it.
async fn wait_child(
    client: &Client,
    id: ThreadId,
    mut run: Option<viz_client::protocol::RunId>,
    timeout: Option<Duration>,
) -> Result<ChildThread> {
    let started = tokio::time::Instant::now();
    loop {
        let task = client.request(&ReadChild { thread: id, run }).await?;
        run = task.run;
        if !matches!(task.status, RunStatus::Queued | RunStatus::Running) {
            return Ok(task);
        }
        if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
            return Err(Error::StillRunning {
                task: id,
                status: task.status,
            });
        }
        if let Some(question) = child_question(client, &task).await? {
            let RequestBody::Question { message, .. } = question_body(&question);
            return Err(Error::ChildAsks {
                task: id,
                message: message.clone(),
            });
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Waits for `run`, or the thread's current turn, and returns its answer.
pub async fn wait_run(
    client: &Client,
    thread: ThreadId,
    run: Option<viz_client::protocol::RunId>,
) -> Result<String> {
    loop {
        let result = client
            .request(&WaitThread {
                thread,
                run,
                timeout_ms: Some(1_000),
            })
            .await?;
        if result.timed_out {
            if let Some(question) = pending_question(client, thread).await? {
                let RequestBody::Question { message, .. } = question_body(&question);
                return Err(Error::ThreadAsks {
                    thread,
                    message: message.clone(),
                });
            }
            continue;
        }
        let run = result.run.ok_or(Error::NoTurn(thread))?;
        return match run.state {
            RunState::Completed { answer } => Ok(answer.unwrap_or_default()),
            RunState::Failed { error } => Err(RunError::Failed(error).into()),
            RunState::Interrupted { error } => Err(RunError::Interrupted(error).into()),
            RunState::Cancelled => Err(RunError::Cancelled.into()),
            RunState::Queued | RunState::Running => Err(RunError::Unfinished.into()),
        };
    }
}

/// The question a running task's child is waiting on, wherever it runs.
async fn child_question(client: &Client, task: &ChildThread) -> Result<Option<RunRequest>> {
    if !task.reachable || !task.started || task.status != RunStatus::Running {
        return Ok(None);
    }
    let mut question = client
        .request(&ReadChildQuestion {
            thread: task.id,
            run: task.run,
        })
        .await?
        .question;
    if let Some(question) = &mut question {
        hydrate_question(client, question).await?;
    }
    Ok(question)
}

async fn pending_question(client: &Client, thread: ThreadId) -> Result<Option<RunRequest>> {
    let mut state = client.request(&ReadThreadState { thread }).await?.state;
    state.hydrate_thread_state(client, thread).await?;
    let Some(mut request) = pending(&state.requests).next().cloned() else {
        return Ok(None);
    };
    hydrate_question(client, &mut request).await?;
    Ok(Some(request))
}

/// Replaces a projected question body with its full content-plane copy.
async fn hydrate_question(client: &Client, request: &mut RunRequest) -> Result<()> {
    if request.body.inline().is_some() {
        return Ok(());
    }
    let body = viz_client::content::request_body(client, request.thread, request.id).await?;
    request.body = viz_client::protocol::RequestBodyView::Inline(body);
    Ok(())
}

fn pending(requests: &[RunRequest]) -> impl Iterator<Item = &RunRequest> {
    requests
        .iter()
        .filter(|request| matches!(request.state, RequestState::Pending))
}

async fn answer_thread(
    client: &Client,
    thread: ThreadId,
    args: AnswerArgs,
    out: Output,
) -> Result<()> {
    let question = pending_question(client, thread)
        .await?
        .ok_or(Error::ThreadHasNoQuestion(thread))?;
    let answer = build_answer(&question, args)?;
    let request: HarnessRequestId = question.id;
    let answered = client
        .request(&AnswerRequest {
            thread,
            request,
            answer,
            on_behalf_of: std::env::var(THREAD_ENV)
                .ok()
                .and_then(|id| id.parse().ok()),
        })
        .await?;
    out.print(&answered, |w| writeln!(w, "answered"))
}

fn build_answer(question: &RunRequest, args: AnswerArgs) -> Result<RequestAnswer, AnswerError> {
    if args.decline {
        return Ok(RequestAnswer::Decline);
    }
    let RequestBody::Question { schema, .. } = question_body(question);
    let fields = question_fields(schema);
    let mut given = args.fields;
    let text = args.text.join(" ");
    if !text.trim().is_empty() {
        let [field] = fields.as_slice() else {
            return Err(AnswerError::NotOneField(fields.len()));
        };
        given.push((field.name.to_owned(), text));
    }
    let mut values = std::collections::BTreeMap::new();
    for (name, text) in given {
        let field = fields
            .iter()
            .find(|field| field.name == name)
            .ok_or_else(|| AnswerError::NoField(name.clone()))?;
        let value: FormValue = match field.parse_text(text) {
            Ok(value) => value,
            Err(source) => return Err(AnswerError::Field { name, source }),
        };
        values.insert(name, value);
    }
    for field in &fields {
        if field.required && !values.contains_key(field.name) {
            return Err(AnswerError::Required(field.name.to_owned()));
        }
    }
    Ok(RequestAnswer::Accept { fields: values })
}

fn is_local(environment: &str, task: &ChildThread) -> bool {
    environment == task.environment
}

fn environment_note(environment: &str, task: &ChildThread) -> String {
    if is_local(environment, task) {
        String::new()
    } else {
        format!(" (on {})", task.environment)
    }
}

fn write_child(w: &mut impl io::Write, task: &ChildThread) -> io::Result<()> {
    writeln!(w, "thread:  {}", task.id)?;
    writeln!(w, "title:   {}", task.title)?;
    writeln!(w, "status:  {}", delegation_status(task.status))?;
    writeln!(w, "env:     {}", task.environment)?;
    if !task.reachable {
        writeln!(w, "         (environment unreachable)")?;
    }
    if let Some(text) = task.result.as_deref().or(task.error.as_deref()) {
        writeln!(w, "\n{text}")?;
    }
    Ok(())
}

fn write_result(w: &mut impl io::Write, task: &ChildThread) -> io::Result<()> {
    match (task.status, task.result.as_deref(), task.error.as_deref()) {
        (RunStatus::Completed, Some(result), _) => writeln!(w, "{result}"),
        (_, _, Some(error)) => writeln!(w, "{}: {error}", delegation_status(task.status)),
        (status, ..) => writeln!(w, "{}", delegation_status(status)),
    }
}

const fn question_body(request: &RunRequest) -> &RequestBody {
    request
        .body
        .inline()
        .expect("a question is hydrated before use")
}

fn write_question(w: &mut impl io::Write, request: &RunRequest) -> io::Result<()> {
    let RequestBody::Question { message, schema } = question_body(request);
    writeln!(w, "\nwaiting on a question: {message}")?;
    for field in question_fields(schema) {
        let required = if field.required { ", required" } else { "" };
        writeln!(w, "  --field {}=…  ({}{required})", field.name, field.title)?;
    }
    Ok(())
}

fn write_entry(w: &mut impl io::Write, data: &EntryData, verbose: bool) -> io::Result<()> {
    use viz_client::protocol::Body;
    match data {
        EntryData::Prompt { prompt } => writeln!(w, "\n> {}\n", prompt.display_text().trim()),
        EntryData::Transcript(entry) => match &entry.body {
            Body::Text(segment) => write!(w, "{}", segment.text),
            Body::Thought(segment) if verbose => writeln!(w, "[thinking] {}", segment.text.trim()),
            Body::Tool(call) if verbose => writeln!(w, "\n[tool] {}", call.title),
            Body::Plan(_) if verbose => writeln!(w, "\n[plan]"),
            Body::Compaction(_) => writeln!(w, "\n[context compacted]"),
            _ => Ok(()),
        },
        EntryData::TaskResult { text, outcome, .. } => {
            let title = outcome
                .as_ref()
                .map_or("a subagent", |outcome| &outcome.title);
            writeln!(w, "\n[result from {title}] {}", text.trim())
        }
        EntryData::Run(end) => match &end.error {
            Some(error) => writeln!(w, "\n[failed] {error}"),
            None => writeln!(w),
        },
        _ => Ok(()),
    }
}
