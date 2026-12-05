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
    pub state: RequestState,
    /// The whole body, or a preview when the full form is too large for a
    /// control frame. A deferred body is not answerable; read the original
    /// over the content plane before opening the form.
    pub body: RequestBodyView,
}

/// A request body as delivered on the control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RequestBodyView {
    /// The complete body, safe to show and answer.
    Inline(RequestBody),
    /// The body could not fit a control frame. The message is enough to show
    /// the request; the schema must be read over the content plane.
    Deferred { message_preview: String },
}

impl RequestBodyView {
    /// The full body when this view carries one. A deferred view is display
    /// text only and must not be turned into a form.
    #[must_use]
    pub const fn inline(&self) -> Option<&RequestBody> {
        match self {
            Self::Inline(body) => Some(body),
            Self::Deferred { .. } => None,
        }
    }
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

/// The resolved shape of a request after an answer: enough for clients to
/// update local state without returning the full body, which stays on the
/// content plane so an answer response cannot exceed a frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AnsweredRequest {
    pub thread: ThreadId,
    pub request: HarnessRequestId,
    pub run: RunId,
    pub state: RequestState,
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
