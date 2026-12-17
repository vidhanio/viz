use std::{
    collections::BTreeMap,
    io::{self, IsTerminal as _, Read as _},
};

use clap::{Args, Subcommand};
use clap_complete::ArgValueCompleter;
use viz_protocol::{
    EntryCursor, Patch, QuestionAnswer, Request, RequestId, Response, ThreadId, ThreadSettings,
};

use crate::{
    completers::Value as CompletionValue,
    context::Context,
    error::{Error, Exit, Result},
    settings::SettingsArgs,
};
#[derive(Debug, Subcommand)]
pub enum ThreadCommand {
    /// Launch a new thread, optionally with an initial prompt.
    Launch(LaunchArgs),
    /// List this environment's threads.
    List(ListArgs),
    /// Show one thread's status, options, and pending question.
    Show {
        /// Thread identifier.
        #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
        thread: ThreadId,
    },
    /// Print a thread's transcript.
    Read(ReadArgs),
    /// Send a prompt to a thread.
    Send(SendArgs),
    /// Wait for a thread's current turn to settle.
    Wait(WaitArgs),
    /// Stop a thread's running turn.
    Stop {
        /// Thread identifier.
        #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
        thread: ThreadId,
    },
    /// Change a thread's settings; they apply from its next turn.
    Set(SetArgs),
    /// Fork a thread into a new thread with a copy of its transcript.
    Fork(ForkArgs),
    /// Answer a pending question.
    Answer {
        /// Thread identifier.
        #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
        thread: ThreadId,
        #[command(flatten)]
        answer: AnswerArgs,
    },
}
impl ThreadCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Launch(args) => Self::launch(context, args).await,
            Self::List(args) => Self::list(context, args).await,
            Self::Show { thread } => Self::show(context, thread).await,
            Self::Read(args) => Self::read(context, args).await,
            Self::Send(args) => Self::send(context, args).await,
            Self::Wait(args) => Self::wait(context, args).await,
            Self::Stop { thread } => Self::stop(context, thread).await,
            Self::Set(args) => Self::set(context, args).await,
            Self::Fork(args) => Self::fork(context, args).await,
            Self::Answer { thread, answer } => Self::answer(context, thread, &answer).await,
        }
    }

    async fn launch(context: &Context, args: LaunchArgs) -> Result<Exit> {
        let cwd = context.resolve_path(args.cwd.as_deref())?;
        let prompt = args.prompt_text();
        let response = context
            .request(Request::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd,
                parent: None,
                title: args.title,
                worktree_branch: args.worktree_branch,
                harness: args.harness,
                settings: args.settings.apply(ThreadSettings::default()),
                prompt,
                attachments: Vec::new(),
            })
            .await?;
        let Response::Thread(detail) = response else {
            return Err(Error::unexpected("thread.launch", &response));
        };
        context.print(detail.as_ref())?;
        Ok(Exit::Success)
    }

    async fn list(context: &Context, args: ListArgs) -> Result<Exit> {
        let snapshot = context.snapshot().await?;
        let mut threads: Vec<_> = snapshot
            .threads
            .into_iter()
            .filter(|thread| thread.archived == args.archived)
            .collect();
        threads.truncate(args.limit);
        context.print(threads.as_slice())?;
        Ok(Exit::Success)
    }

    async fn show(context: &Context, thread: ThreadId) -> Result<Exit> {
        let response = context
            .request(Request::ThreadGet { id: thread.clone() })
            .await?;
        let Response::Thread(detail) = response else {
            return Err(Error::unexpected("thread.get", &response));
        };
        context.print(detail.as_ref())?;
        Ok(Exit::Success)
    }

    async fn read(context: &Context, args: ReadArgs) -> Result<Exit> {
        let response = context
            .request(Request::ThreadEntries {
                id: args.thread,
                cursor: EntryCursor::Latest,
                limit: Some(args.limit),
            })
            .await?;
        context.print_entries(&response)?;
        Ok(Exit::Success)
    }

    async fn send(context: &Context, args: SendArgs) -> Result<Exit> {
        let text = args.text()?;
        let response = context
            .request(Request::ThreadSend {
                id: args.thread,
                text,
                attachments: Vec::new(),
            })
            .await?;
        let Response::Turn(turn) = response else {
            return Err(Error::unexpected("thread.send", &response));
        };
        context.print(&turn)?;
        Ok(Exit::Success)
    }

    async fn wait(context: &Context, args: WaitArgs) -> Result<Exit> {
        context
            .wait(
                Request::ThreadWait {
                    id: args.thread,
                    timeout_ms: args.timeout.map(|seconds| seconds.saturating_mul(1000)),
                },
                "thread.wait",
            )
            .await
    }

    async fn stop(context: &Context, thread: ThreadId) -> Result<Exit> {
        let response = context
            .request(Request::ThreadStop { id: thread.clone() })
            .await?;
        context.expect_ok("thread.stop", &response, |out| {
            writeln!(out, "stop requested {thread}")
        })
    }

    async fn set(context: &Context, args: SetArgs) -> Result<Exit> {
        if args.settings.is_empty() {
            return Err(Error::InvalidInput("no setting given to change".into()));
        }
        let response = context
            .request(Request::ThreadGet {
                id: args.thread.clone(),
            })
            .await?;
        let Response::Thread(detail) = response else {
            return Err(Error::unexpected("thread.get", &response));
        };
        let response = context
            .request(Request::ThreadUpdate {
                id: args.thread,
                title: None,
                archived: None,
                unread: None,
                harness: Patch::Unchanged,
                settings: Some(args.settings.apply(detail.summary.settings)),
            })
            .await?;
        let Response::Thread(detail) = response else {
            return Err(Error::unexpected("thread.update", &response));
        };
        context.print(detail.as_ref())?;
        Ok(Exit::Success)
    }

    async fn fork(context: &Context, args: ForkArgs) -> Result<Exit> {
        let response = context
            .request(Request::ThreadFork {
                id: args.thread,
                up_to_seq: args.up_to_seq,
                title: args.title,
                worktree_branch: args.worktree_branch,
            })
            .await?;
        let Response::Thread(detail) = response else {
            return Err(Error::unexpected("thread.fork", &response));
        };
        context.print(detail.as_ref())?;
        Ok(Exit::Success)
    }

    async fn answer(context: &Context, thread: ThreadId, args: &AnswerArgs) -> Result<Exit> {
        let (request_id, answer) = args.resolve()?;
        let response = context
            .request(Request::QuestionAnswer {
                thread_id: thread.clone(),
                request_id: request_id.clone(),
                answer,
            })
            .await?;
        context.expect_ok("question.answer", &response, |out| {
            writeln!(out, "answered {request_id} on {thread}")
        })
    }
}
#[derive(Debug, Args)]
pub struct LaunchArgs {
    /// Working directory; defaults to the current directory.
    #[arg(long)]
    cwd: Option<std::path::PathBuf>,
    /// Display title.
    #[arg(long)]
    title: Option<String>,
    /// Create a managed worktree on this branch for the new thread.
    #[arg(long)]
    worktree_branch: Option<String>,
    /// Harness identifier.
    #[arg(long, add = ArgValueCompleter::new(CompletionValue::Harness))]
    harness: Option<String>,
    #[command(flatten)]
    settings: SettingsArgs,
    /// Initial prompt.
    prompt: Vec<String>,
}
impl LaunchArgs {
    fn prompt_text(&self) -> Option<String> {
        let text = self.prompt.join(" ");
        (!text.trim().is_empty()).then_some(text)
    }
}

/// `viz thread set`.
#[derive(Debug, Args)]
pub struct SetArgs {
    /// Thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    thread: ThreadId,
    #[command(flatten)]
    settings: SettingsArgs,
}

/// `viz thread fork`.
#[derive(Debug, Args)]
pub struct ForkArgs {
    /// Source thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    thread: ThreadId,
    /// Copy entries up to and including this sequence number.
    #[arg(long)]
    up_to_seq: Option<i64>,
    /// Display title; defaults to the source title.
    #[arg(long)]
    title: Option<String>,
    /// Create a managed worktree on this branch for the forked thread.
    #[arg(long)]
    worktree_branch: Option<String>,
}
#[derive(Debug, Args)]
pub struct ListArgs {
    /// List archived threads instead of active ones.
    #[arg(long)]
    archived: bool,
    /// At most this many threads.
    #[arg(short = 'n', long, default_value_t = 50)]
    limit: usize,
}
#[derive(Debug, Args)]
pub struct ReadArgs {
    /// Thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    thread: ThreadId,
    /// At most this many entries, newest.
    #[arg(short = 'n', long, default_value_t = 100)]
    limit: u32,
}
#[derive(Debug, Args)]
pub struct SendArgs {
    /// Thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    thread: ThreadId,
    /// Prompt text; reads piped stdin when empty.
    prompt: Vec<String>,
}
impl SendArgs {
    fn text(&self) -> Result<String> {
        let text = self.prompt.join(" ");
        if !text.trim().is_empty() {
            return Ok(text);
        }
        let mut piped = String::new();
        if !io::stdin().is_terminal() {
            io::stdin().read_to_string(&mut piped)?;
        }
        if piped.trim().is_empty() {
            return Err(Error::NothingToSend);
        }
        Ok(piped)
    }
}
#[derive(Debug, Args)]
pub struct WaitArgs {
    /// Thread identifier.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    thread: ThreadId,
    /// Give up after this many seconds.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
}
/// `viz thread answer` flags.
#[derive(Debug, Args)]
pub struct AnswerArgs {
    /// Pending request identifier.
    request: RequestId,
    /// String form field as `name=value`; repeatable.
    #[arg(long = "field", value_name = "NAME=VALUE", value_parser = parse_text_field)]
    fields: Vec<(String, serde_json::Value)>,
    /// Typed JSON form field as `name=<json>`; repeatable.
    #[arg(long = "json-field", value_name = "NAME=JSON", value_parser = parse_json_field)]
    json_fields: Vec<(String, serde_json::Value)>,
    /// Decline the pending request.
    #[arg(long)]
    decline: bool,
    /// Cancel the pending request.
    #[arg(long)]
    cancel: bool,
}
impl AnswerArgs {
    /// The request and its answer.
    ///
    /// # Errors
    /// Fails when more than one kind of answer is chosen or a field is given
    /// twice.
    pub(crate) fn resolve(&self) -> Result<(RequestId, QuestionAnswer)> {
        let has_fields = !self.fields.is_empty() || !self.json_fields.is_empty();
        let choices = [has_fields, self.decline, self.cancel];
        if choices.iter().filter(|chosen| **chosen).count() > 1 {
            return Err(Error::InvalidInput("contradictory answer choices".into()));
        }
        let answer = if self.cancel {
            QuestionAnswer::Cancel
        } else if self.decline {
            QuestionAnswer::Decline
        } else {
            let mut fields = BTreeMap::new();
            for (name, value) in self.fields.iter().chain(&self.json_fields) {
                if fields.insert(name.clone(), value.clone()).is_some() {
                    return Err(Error::InvalidInput(format!(
                        "answer field {name} given more than once"
                    )));
                }
            }
            QuestionAnswer::Accept { fields }
        };
        Ok((self.request.clone(), answer))
    }
}
fn split_field(text: &str) -> Result<(&str, &str), String> {
    let (name, value) = text.split_once('=').ok_or("expected name=value")?;
    if name.is_empty() {
        return Err("field name must not be empty".into());
    }
    Ok((name, value))
}
fn parse_text_field(text: &str) -> Result<(String, serde_json::Value), String> {
    let (name, value) = split_field(text)?;
    Ok((name.to_owned(), serde_json::Value::String(value.to_owned())))
}
fn parse_json_field(text: &str) -> Result<(String, serde_json::Value), String> {
    let (name, raw) = split_field(text)?;
    let value = serde_json::from_str(raw)
        .map_err(|error| format!("invalid JSON for field {name}: {error}"))?;
    Ok((name.to_owned(), value))
}
