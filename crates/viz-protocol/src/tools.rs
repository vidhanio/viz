//! Typed arguments for viz's MCP tools, shared by the CLI bridge and the
//! server's ACP-hosted MCP handler.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::{QuestionAnswer, Request, RequestId, ThreadId, ThreadRef, TimerId, WorktreeMode};

/// Parameters for `agent_spawn`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpawnArgs {
    /// Task prompt for the subagent.
    pub prompt: String,
    /// Optional display title.
    pub title: Option<String>,
    /// Optional target environment; default is this thread's environment.
    pub env: Option<String>,
    /// Whether to inherit the working tree or create an isolated worktree.
    pub worktree: Option<WorktreeArg>,
    /// Optional harness identifier.
    pub harness: Option<String>,
    /// Optional model identifier.
    pub model: Option<String>,
    /// Optional dedup key unique per parent thread.
    pub key: Option<String>,
}

/// Worktree mode named by MCP tool arguments.
#[derive(Debug, Deserialize, JsonSchema)]
pub enum WorktreeArg {
    /// Run in the parent thread's working directory.
    Inherit,
    /// Create a dedicated managed worktree.
    Isolated,
}

impl WorktreeArg {
    #[must_use]
    pub const fn mode(self) -> WorktreeMode {
        match self {
            Self::Inherit => WorktreeMode::Inherit,
            Self::Isolated => WorktreeMode::Isolated,
        }
    }
}

impl SpawnArgs {
    /// Builds the spawn request for `parent_id`.
    #[must_use]
    pub fn into_request(self, parent_id: ThreadId) -> Request {
        Request::AgentSpawn {
            parent_id,
            prompt: self.prompt,
            title: self.title,
            env: self.env,
            worktree: self
                .worktree
                .map_or(WorktreeMode::Inherit, WorktreeArg::mode),
            harness: self.harness,
            model: self.model,
            dedup_key: self.key,
        }
    }
}

/// Parameters naming one child thread, optionally with its environment.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChildArgs {
    /// Child thread identifier.
    #[schemars(with = "String")]
    pub child: ThreadId,
    /// Optional environment owning the child; defaults to this thread's.
    pub env: Option<String>,
}

impl ChildArgs {
    /// Thread reference, defaulting to `default_env`.
    #[must_use]
    pub fn thread_ref(self, default_env: &str) -> ThreadRef {
        ThreadRef {
            env: self.env.unwrap_or_else(|| default_env.to_owned()),
            thread_id: self.child,
        }
    }

    /// Builds an `agent.show` request.
    #[must_use]
    pub fn into_show_request(self, default_env: &str) -> Request {
        Request::AgentShow {
            child: self.thread_ref(default_env),
        }
    }

    /// Builds an `agent.cancel` request.
    #[must_use]
    pub fn into_cancel_request(self, default_env: &str) -> Request {
        Request::AgentCancel {
            child: self.thread_ref(default_env),
        }
    }
}

/// Parameters for `agent_send`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AgentSendArgs {
    /// Child thread identifier.
    #[schemars(with = "String")]
    pub child: ThreadId,
    /// Follow-up prompt text.
    pub text: String,
    /// Optional environment owning the child; defaults to this thread's.
    pub env: Option<String>,
}

impl AgentSendArgs {
    /// Builds an `agent.send` request.
    #[must_use]
    pub fn into_request(self, default_env: &str) -> Request {
        Request::AgentSend {
            child: ThreadRef {
                env: self.env.unwrap_or_else(|| default_env.to_owned()),
                thread_id: self.child,
            },
            text: self.text,
            attachments: Vec::new(),
        }
    }
}

/// Parameters for `agent_wait`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AgentWaitArgs {
    /// Child thread identifier.
    #[schemars(with = "String")]
    pub child: ThreadId,
    /// Optional timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Optional environment owning the child; defaults to this thread's.
    pub env: Option<String>,
}

impl AgentWaitArgs {
    /// Builds an `agent.wait` request.
    #[must_use]
    pub fn into_request(self, default_env: &str) -> Request {
        Request::AgentWait {
            child: ThreadRef {
                env: self.env.unwrap_or_else(|| default_env.to_owned()),
                thread_id: self.child,
            },
            timeout_ms: self.timeout_ms,
        }
    }
}

/// One validated answer choice shared by CLI flags and MCP tool arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnswerInput {
    pub option: Option<String>,
    pub fields: Vec<(String, Value)>,
    pub decline: bool,
    pub cancel: bool,
}

impl AnswerInput {
    /// Resolves the answer choices to a [`QuestionAnswer`].
    ///
    /// # Errors
    /// Returns an error when more than one choice kind is selected or a field
    /// is supplied twice.
    pub fn resolve(self) -> Result<QuestionAnswer, String> {
        let choices = [
            self.option.is_some(),
            !self.fields.is_empty(),
            self.decline,
            self.cancel,
        ];
        if choices.iter().filter(|chosen| **chosen).count() > 1 {
            return Err("contradictory answer choices".into());
        }
        if self.cancel {
            return Ok(QuestionAnswer::Cancel);
        }
        if self.decline {
            return Ok(QuestionAnswer::Decline);
        }
        if let Some(option_id) = self.option {
            return Ok(QuestionAnswer::Permission { option_id });
        }
        let mut fields = BTreeMap::new();
        for (name, value) in self.fields {
            if fields.insert(name.clone(), value).is_some() {
                return Err(format!("answer field {name} given more than once"));
            }
        }
        Ok(QuestionAnswer::Accept { fields })
    }
}

/// Parameters for `agent_answer`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct AgentAnswerArgs {
    /// Child thread identifier.
    #[schemars(with = "String")]
    pub child: ThreadId,
    /// Pending question identifier.
    #[schemars(with = "String")]
    pub request_id: RequestId,
    /// Optional environment owning the child; defaults to this thread's.
    pub env: Option<String>,
    /// Selected permission option ID.
    pub option_id: Option<String>,
    /// Accepted string form fields.
    pub fields: Option<BTreeMap<String, String>>,
    /// Accepted JSON form fields.
    pub json_fields: Option<BTreeMap<String, Value>>,
    /// Decline or reject the question.
    pub decline: Option<bool>,
    /// Cancel the question.
    pub cancel: Option<bool>,
}

impl AgentAnswerArgs {
    /// Builds an `agent.answer` request.
    ///
    /// # Errors
    /// Returns an error when no answer kind was supplied.
    pub fn into_request(self, default_env: &str) -> Result<Request, String> {
        let child = ThreadRef {
            env: self.env.clone().unwrap_or_else(|| default_env.to_owned()),
            thread_id: self.child.clone(),
        };
        let request_id = self.request_id.clone();
        let answer = self.into_answer()?;
        Ok(Request::AgentAnswer {
            child,
            request_id,
            answer,
        })
    }

    /// Resolves the answer fields to a [`QuestionAnswer`].
    ///
    /// # Errors
    /// Returns an error when contradictory choices or duplicate fields are
    /// supplied.
    pub fn into_answer(self) -> Result<QuestionAnswer, String> {
        let mut fields: Vec<(String, Value)> = self
            .fields
            .unwrap_or_default()
            .into_iter()
            .map(|(name, value)| (name, Value::String(value)))
            .collect();
        if let Some(json_fields) = self.json_fields {
            fields.extend(json_fields);
        }
        AnswerInput {
            option: self.option_id,
            fields,
            decline: self.decline.unwrap_or(false),
            cancel: self.cancel.unwrap_or(false),
        }
        .resolve()
    }
}

/// Parameters for `remind`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemindArgs {
    /// Bot handle.
    pub bot: String,
    /// Trigger time as a Unix timestamp in milliseconds.
    pub due_at: i64,
    /// Prompt delivered when the timer fires.
    pub prompt: String,
    /// Optional five-field cron expression for a recurring timer.
    pub recurrence: Option<String>,
    /// Optional Discord channel identifier for routing replies.
    pub reply_to: Option<String>,
}

impl RemindArgs {
    /// Builds a `bot.remind` request.
    #[must_use]
    pub fn into_request(self) -> Request {
        Request::BotRemind {
            bot: self.bot,
            due_at: self.due_at,
            recurrence: self.recurrence,
            prompt: self.prompt,
            reply_to: self.reply_to,
        }
    }
}

/// Parameters for `reminders`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RemindersArgs {
    /// Optional bot handle filter.
    pub bot: Option<String>,
}

impl RemindersArgs {
    /// Builds a `bot.reminders` request.
    #[must_use]
    pub fn into_request(self) -> Request {
        Request::BotReminders { bot: self.bot }
    }
}

/// Parameters for `cancel_reminder`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CancelReminderArgs {
    /// Timer identifier to remove.
    #[schemars(with = "String")]
    pub id: TimerId,
}

impl CancelReminderArgs {
    /// Builds a `bot.cancel_reminder` request.
    #[must_use]
    pub fn into_request(self) -> Request {
        Request::BotCancelReminder { id: self.id }
    }
}

/// Parameters for `search`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Full-text query.
    pub query: String,
    /// Optional thread filter.
    #[schemars(with = "String")]
    pub thread_id: Option<ThreadId>,
    /// Maximum number of hits.
    pub limit: Option<u32>,
}

impl SearchArgs {
    /// Builds a `search` request.
    #[must_use]
    pub fn into_request(self) -> Request {
        Request::Search {
            query: self.query,
            thread_id: self.thread_id,
            limit: self.limit,
        }
    }
}
