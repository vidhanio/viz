//! Commands that manage threads and subagents, for users and for agents that
//! viz runs. An agent's shell has `VIZ_THREAD` set, so `viz agent` acts for
//! its own thread without being told which one.

use std::{
    io::{self, Write as _},
    time::Duration,
};

use anyhow::{Context as _, bail};
use clap::{Args, Subcommand};
use clap_complete::ArgValueCandidates;
use serde::Serialize;
use viz_client::{
    Driver,
    present::task_status,
    protocol::{
        AnswerRequest, AnswerTask, CancelTask, DelegateTask, EntryAnchor, EntryData, FormValue,
        HarnessRequestId, IdempotencyKey, ListEntries, ListEnvironments, ListHarnesses,
        ListProjects, ListTasks, ListThreads, Placement, Prompt, ReadTaskQuestion, ReadThreadState,
        RequestAnswer, RequestBody, RequestState, RunRequest, RunState, SendInput, StopScope,
        StopThread, Task, TaskId, TaskStatus, ThreadId, WaitThread, WorktreeTarget,
        question_fields,
    },
};

use crate::complete;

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
    /// Start a subagent on a self-contained task, and print its task id. Wait
    /// for or list it to read its result.
    Spawn(Spawn),
    /// List the subagents a thread started.
    List(Parent),
    /// Show a subagent, its result, and any question it is waiting on.
    Show {
        #[arg(add = ArgValueCandidates::new(complete::tasks))]
        task: TaskId,
    },
    /// Wait for a subagent to finish and print its result.
    Wait {
        #[arg(add = ArgValueCandidates::new(complete::tasks))]
        task: TaskId,
        /// Give up after this many seconds.
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Answer the question a subagent is waiting on.
    Answer {
        #[arg(add = ArgValueCandidates::new(complete::tasks))]
        task: TaskId,
        #[command(flatten)]
        answer: AnswerArgs,
    },
    /// Stop a subagent and everything it started.
    Cancel {
        #[arg(add = ArgValueCandidates::new(complete::tasks))]
        task: TaskId,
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
        conflicts_with_all = ["worktree", "harness", "model", "env"],
        add = ArgValueCandidates::new(complete::tasks)
    )]
    to: Option<TaskId>,
    /// Run in a new Git worktree, isolating its changes.
    #[arg(short, long)]
    worktree: bool,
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
    /// Idempotency key: a retry with the same key returns the same task.
    #[arg(long)]
    key: Option<String>,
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
pub async fn agent(client: &Driver, command: AgentCommand, out: Output) -> anyhow::Result<()> {
    match command {
        AgentCommand::Spawn(spawn) => self::spawn(client, spawn, out).await,
        AgentCommand::List(parent) => {
            let tasks = client
                .request(&ListTasks {
                    parent: parent.parent,
                })
                .await?
                .tasks;
            let mut listed = Vec::with_capacity(tasks.len());
            for task in &tasks {
                listed.push(Shown {
                    task,
                    question: task_question(client, task).await?,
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
                        task_status(task.status)
                    };
                    writeln!(
                        w,
                        "{}  {status:<9}  {}{}",
                        task.id,
                        task.title,
                        environment_note(client, task)
                    )?;
                }
                Ok(())
            })
        }
        AgentCommand::Show { task } => {
            let task = find_task(client, task).await?;
            let question = task_question(client, &task).await?;
            out.print(
                &Shown {
                    task: &task,
                    question: question.clone(),
                },
                |w| {
                    write_task(w, &task)?;
                    if let Some(question) = &question {
                        write_question(w, question)?;
                    }
                    Ok(())
                },
            )
        }
        AgentCommand::Wait { task, timeout } => {
            let task = wait_task(client, task, timeout.map(Duration::from_secs)).await?;
            out.print(&task, |w| write_result(w, &task))
        }
        AgentCommand::Answer { task, answer } => {
            let task = find_task(client, task).await?;
            let question = task_question(client, &task)
                .await?
                .with_context(|| format!("task {} is not waiting on a question", task.id))?;
            let answered = client
                .request(&AnswerTask {
                    task: task.id,
                    request: question.id,
                    answer: build_answer(&question, answer)?,
                })
                .await?;
            out.print(&answered, |w| writeln!(w, "answered"))
        }
        AgentCommand::Cancel { task } => {
            let task = client.request(&CancelTask { task, parent: None }).await?;
            out.print(&task, |w| writeln!(w, "cancelled {}", task.id))
        }
    }
}

async fn spawn(client: &Driver, spawn: Spawn, out: Output) -> anyhow::Result<()> {
    let parent = spawn
        .parent
        .parent
        .context("no delegating thread: pass --parent, or run this from an agent viz started")?;
    let (thread, environment) = match spawn.to {
        Some(id) => {
            let task = find_task(client, id).await?;
            let thread = task
                .thread
                .with_context(|| format!("task {id} has not started a thread yet"))?;
            (Some(thread), Some(task.environment))
        }
        None => (None, spawn.env),
    };
    let task = client
        .request(&DelegateTask {
            parent,
            text: spawn.text.join(" "),
            title: spawn.title,
            environment,
            placement: Placement {
                project: None,
                worktree: spawn.worktree.then_some(WorktreeTarget::New {
                    base: None,
                    branch: None,
                }),
                harness: spawn.harness,
                model: spawn.model,
                thinking: spawn.thinking,
            },
            thread,
            attachments: Vec::new(),
            request_id: spawn
                .key
                .map(IdempotencyKey::try_from)
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
        })
        .await?;
    let task = if spawn.wait {
        wait_task(client, task.id, None).await?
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
                environment_note(client, &task),
                task.id
            )
        }
    })
}

/// A task and the question its child is waiting on.
#[derive(Serialize)]
struct Shown<'a> {
    #[serde(flatten)]
    task: &'a Task,
    question: Option<RunRequest>,
}

/// `viz thread …`
pub async fn thread(client: &Driver, command: ThreadCommand, out: Output) -> anyhow::Result<()> {
    match command {
        ThreadCommand::List {
            archived,
            project,
            limit,
        } => list_threads(client, archived, project, limit, out).await,
        ThreadCommand::Show { thread } => {
            let state = client.request(&ReadThreadState { thread }).await?.state;
            out.print(&state, |w| {
                writeln!(w, "thread:  {thread}")?;
                writeln!(
                    w,
                    "status:  {}",
                    format!("{:?}", state.status).to_lowercase()
                )?;
                writeln!(w, "harness: {}", state.harness)?;
                writeln!(w, "cwd:     {}", state.cwd)?;
                if state.held {
                    writeln!(w, "queue:   held until the next message")?;
                }
                for request in pending(&state.requests) {
                    write_question(w, request)?;
                }
                Ok(())
            })
        }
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
                })
                .await?;
            out.print(&thread, |w| writeln!(w, "stopped {thread}"))
        }
        ThreadCommand::Answer { thread, answer } => {
            answer_thread(client, thread, answer, out).await
        }
    }
}

async fn list_threads(
    client: &Driver,
    archived: bool,
    project: Option<String>,
    limit: usize,
    out: Output,
) -> anyhow::Result<()> {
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
pub async fn list(client: &Driver, what: ListWhat, out: Output) -> anyhow::Result<()> {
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
    ) -> anyhow::Result<()> {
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

async fn find_task(client: &Driver, id: TaskId) -> anyhow::Result<Task> {
    client
        .request(&ListTasks { parent: None })
        .await?
        .tasks
        .into_iter()
        .find(|task| task.id == id)
        .with_context(|| format!("no task {id}"))
}

/// Polls `id` until it settles, or its child asks a question. Tasks settle
/// through the delegating server's driver, which already follows the child,
/// so a poll costs one local read, plus one for the question while running.
async fn wait_task(client: &Driver, id: TaskId, timeout: Option<Duration>) -> anyhow::Result<Task> {
    let started = tokio::time::Instant::now();
    loop {
        let task = find_task(client, id).await?;
        if !matches!(task.status, TaskStatus::Pending | TaskStatus::Running) {
            return Ok(task);
        }
        if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
            bail!("task {id} is still {}", task_status(task.status));
        }
        if let Some(question) = task_question(client, &task).await? {
            let RequestBody::Question { message, .. } = &question.body;
            bail!(
                "task {id} is waiting on a question: {message}\nAnswer it with `viz agent answer {id} <answer>`"
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Waits for `run`, or the thread's current turn, and returns its answer.
async fn wait_run(
    client: &Driver,
    thread: ThreadId,
    run: Option<viz_client::protocol::RunId>,
) -> anyhow::Result<String> {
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
                let RequestBody::Question { message, .. } = &question.body;
                bail!(
                    "thread {thread} is waiting on a question: {message}\nAnswer it with `viz thread answer {thread} <answer>`"
                );
            }
            continue;
        }
        let Some(run) = result.run else {
            bail!("thread {thread} has no turn to wait for");
        };
        return match run.state {
            RunState::Completed { answer } => Ok(answer.unwrap_or_default()),
            RunState::Failed { error } => bail!("{}", error.as_deref().unwrap_or("run failed")),
            RunState::Interrupted { error } => {
                bail!("{}", error.as_deref().unwrap_or("run was interrupted"))
            }
            RunState::Cancelled => bail!("run was cancelled"),
            RunState::Queued | RunState::Running => bail!("wait returned before the run finished"),
        };
    }
}

/// The question a running task's child is waiting on, wherever it runs.
async fn task_question(client: &Driver, task: &Task) -> anyhow::Result<Option<RunRequest>> {
    if task.thread.is_none() || task.status != TaskStatus::Running {
        return Ok(None);
    }
    Ok(client
        .request(&ReadTaskQuestion { task: task.id })
        .await?
        .question)
}

async fn pending_question(client: &Driver, thread: ThreadId) -> anyhow::Result<Option<RunRequest>> {
    let state = client.request(&ReadThreadState { thread }).await?.state;
    Ok(pending(&state.requests).next().cloned())
}

fn pending(requests: &[RunRequest]) -> impl Iterator<Item = &RunRequest> {
    requests
        .iter()
        .filter(|request| matches!(request.state, RequestState::Pending))
}

async fn answer_thread(
    client: &Driver,
    thread: ThreadId,
    args: AnswerArgs,
    out: Output,
) -> anyhow::Result<()> {
    let question = pending_question(client, thread)
        .await?
        .with_context(|| format!("thread {thread} is not waiting on a question"))?;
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

fn build_answer(question: &RunRequest, args: AnswerArgs) -> anyhow::Result<RequestAnswer> {
    if args.decline {
        return Ok(RequestAnswer::Decline);
    }
    let RequestBody::Question { schema, .. } = &question.body;
    let fields = question_fields(schema);
    let mut given = args.fields;
    let text = args.text.join(" ");
    if !text.trim().is_empty() {
        let [field] = fields.as_slice() else {
            bail!(
                "this question has {} fields; answer each with --field name=value",
                fields.len()
            );
        };
        given.push((field.name.to_owned(), text));
    }
    let mut values = std::collections::BTreeMap::new();
    for (name, text) in given {
        let field = fields
            .iter()
            .find(|field| field.name == name)
            .with_context(|| format!("the question has no field {name}"))?;
        let value: FormValue = field
            .parse_text(text)
            .with_context(|| format!("field {name}"))?;
        values.insert(name, value);
    }
    for field in &fields {
        if field.required && !values.contains_key(field.name) {
            bail!("field {} is required", field.name);
        }
    }
    Ok(RequestAnswer::Accept { fields: values })
}

fn is_local(client: &Driver, task: &Task) -> bool {
    client.hello().environment == task.environment
}

fn environment_note(client: &Driver, task: &Task) -> String {
    if is_local(client, task) {
        String::new()
    } else {
        format!(" (on {})", task.environment)
    }
}

fn write_task(w: &mut impl io::Write, task: &Task) -> io::Result<()> {
    writeln!(w, "task:    {}", task.id)?;
    writeln!(w, "title:   {}", task.title)?;
    writeln!(w, "status:  {}", task_status(task.status))?;
    writeln!(w, "env:     {}", task.environment)?;
    if let Some(thread) = task.thread {
        writeln!(w, "thread:  {thread}")?;
    }
    if !task.reachable {
        writeln!(w, "         (environment unreachable)")?;
    }
    if let Some(text) = task.result.as_deref().or(task.error.as_deref()) {
        writeln!(w, "\n{text}")?;
    }
    Ok(())
}

fn write_result(w: &mut impl io::Write, task: &Task) -> io::Result<()> {
    match (task.status, task.result.as_deref(), task.error.as_deref()) {
        (TaskStatus::Completed, Some(result), _) => writeln!(w, "{result}"),
        (_, _, Some(error)) => writeln!(w, "{}: {error}", task_status(task.status)),
        (status, ..) => writeln!(w, "{}", task_status(status)),
    }
}

fn write_question(w: &mut impl io::Write, request: &RunRequest) -> io::Result<()> {
    let RequestBody::Question { message, schema } = &request.body;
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
