//! Questions a harness asks during a run.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{HarnessRequestId, RunId, ThreadId};

/// A durable request issued by a harness while a run is under way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest<Body = RequestBodyView> {
    pub id: HarnessRequestId,
    pub thread: ThreadId,
    pub run: RunId,
    /// Unix milliseconds.
    pub created_at: i64,
    pub state: RequestState,
    /// The whole body, or a preview when the full form is too large for a
    /// inline reply. A deferred body is not answerable; read the original
    /// over `request.body` before opening the form.
    pub body: Body,
}

impl<Body> RunRequest<Body> {
    /// Transforms the body while preserving the request's identity and state.
    pub fn map_body<Mapped>(self, map: impl FnOnce(Body) -> Mapped) -> RunRequest<Mapped> {
        RunRequest {
            id: self.id,
            thread: self.thread,
            run: self.run,
            created_at: self.created_at,
            state: self.state,
            body: map(self.body),
        }
    }
}

/// A request body as delivered on the control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestBodyView {
    /// The complete body, safe to show and answer.
    Inline(RequestBody),
    /// The body did not fit the inline reply. The message is enough to show
    /// the request; the fields must be read over `request.body`.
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestBody {
    /// Fill in a form, or decline to.
    Question {
        message: String,
        /// The form's fields, in the order the harness listed them.
        fields: Vec<crate::QuestionField>,
    },
    /// Open an external URL (such as OAuth or browser authorization), or
    /// decline.
    Url {
        message: String,
        url: String,
        elicitation_id: String,
    },
}

impl RequestBody {
    /// The prompt message presented to the user.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Question { message, .. } | Self::Url { message, .. } => message,
        }
    }
}

/// A reply to a pending request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestAnswer {
    /// Answer a question with values for its fields.
    Accept { fields: BTreeMap<String, FormValue> },
    /// Refuse to answer a question.
    Decline,
}

/// A form field's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FormValue {
    Boolean(bool),
    Number(crate::JsonNumber),
    Text(String),
    Choices(Vec<String>),
}

/// Who answered a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnsweredBy {
    /// A person, through a client.
    User,
    /// The agent of the parent thread that delegated this one.
    Agent(ThreadId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

/// The resolved shape of a request after an answer.
///
/// It carries enough for clients to update local state without returning the
/// full body, which stays on the inline reply so an answer response cannot
/// exceed the message budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnsweredRequest {
    pub thread: ThreadId,
    pub request: HarnessRequestId,
    pub run: RunId,
    pub state: RequestState,
}

/// `thread.answer`: resolve one of a thread's pending requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerRequest {
    pub thread: ThreadId,
    pub request: HarnessRequestId,
    pub answer: RequestAnswer,
    /// The delegating thread answering for its child, when the answer comes
    /// from another environment's agent. A client answers as the user.
    pub on_behalf_of: Option<ThreadId>,
}
