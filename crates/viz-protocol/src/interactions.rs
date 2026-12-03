//! Questions a harness asks during a run.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{HarnessRequestId, RunId, ThreadId};

/// A durable request issued by a harness while a run is under way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunRequest {
    pub id: HarnessRequestId,
    pub thread: ThreadId,
    pub run: RunId,
    /// Unix milliseconds.
    pub created_at: i64,
    pub body: RequestBody,
    pub state: RequestState,
}

/// What the harness asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestBody {
    /// Fill in a form, or decline to.
    Question {
        message: String,
        /// A JSON Schema object whose properties are primitive fields.
        schema: Value,
    },
}

/// A reply to a pending request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestAnswer {
    /// Answer a question with values for its fields.
    Accept { fields: BTreeMap<String, FormValue> },
    /// Refuse to answer a question.
    Decline,
}

/// A form field's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum FormValue {
    Boolean(bool),
    Number(serde_json::Number),
    Text(String),
    Choices(Vec<String>),
}

/// Who answered a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "thread", rename_all = "snake_case")]
pub enum AnsweredBy {
    /// A person, through a client.
    User,
    /// The agent of the parent thread that delegated this one.
    Agent(ThreadId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RequestState {
    Pending,
    Answered {
        at: i64,
        by: AnsweredBy,
        answer: RequestAnswer,
    },
    Withdrawn {
        at: i64,
        reason: Withdrawal,
    },
}

/// Why a request stopped waiting without an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Withdrawal {
    /// The run was stopped.
    Cancelled,
    /// New input steered the run.
    Steered,
    /// The harness withdrew the request or exited.
    Harness,
    /// The run ended.
    TurnEnded,
    /// The server stopped or restarted while the request waited.
    Restarted,
}

/// `thread.answer`: resolve one of a thread's pending requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnswerRequest {
    pub thread: ThreadId,
    pub request: HarnessRequestId,
    pub answer: RequestAnswer,
    /// The delegating thread answering for its child, when the answer comes
    /// from another environment's agent. A client answers as the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<ThreadId>,
}
