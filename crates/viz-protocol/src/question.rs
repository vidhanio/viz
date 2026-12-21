//! Interactive ACP questions and their answers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::RequestId;

/// Interactive request raised by an ACP harness while a turn is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Question {
    /// A structured elicitation form.
    Form {
        /// Identifier matching the in-memory response channel.
        id: RequestId,
        /// Prompt or explanation shown to the user or parent agent.
        message: String,
        /// Structured fields requested by the harness.
        fields: Vec<QuestionField>,
    },
}

impl Question {
    /// Identifier matching the in-memory response channel.
    #[must_use]
    pub const fn id(&self) -> &RequestId {
        match self {
            Self::Form { id, .. } => id,
        }
    }

    /// Prompt shown for the question.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Form { message, .. } => message,
        }
    }
}

/// One input field inside a [`Question::Form`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionField {
    /// Field key returned in [`QuestionAnswer::Accept`].
    pub id: String,
    /// Human-readable label.
    pub label: String,
    /// Optional guidance text.
    pub description: Option<String>,
    /// Field type and optional default value.
    pub kind: QuestionFieldKind,
    /// Whether the caller must provide a value.
    pub required: bool,
}

/// One choice in a [`QuestionFieldKind::Select`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    /// Identifier submitted as the field's value.
    pub id: String,
    /// Human-readable label.
    pub label: String,
}

/// Input widget kind for a [`QuestionField`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QuestionFieldKind {
    /// Free-form text input.
    Text {
        /// Optional pre-filled default.
        default: Option<String>,
    },
    /// Selection from enumerated choices, resolved by [`QuestionOption::id`].
    Select {
        /// Permitted choices.
        options: Vec<QuestionOption>,
        /// Optional pre-selected choice ID.
        default: Option<String>,
    },
    /// Confirmation or boolean toggle.
    Boolean {
        /// Optional default state.
        default: Option<bool>,
    },
}

/// Response submitted to a pending [`Question`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum QuestionAnswer {
    /// Accept the prompt with keyed field values.
    Accept {
        /// Values keyed by [`QuestionField::id`].
        fields: BTreeMap<String, serde_json::Value>,
    },
    /// Decline or cancel the pending question.
    Decline,
    /// Cancel the pending question.
    Cancel,
}
