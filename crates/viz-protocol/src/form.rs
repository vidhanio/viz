//! Typed question form fields and the rules that check their answers.

use serde::{Deserialize, Serialize};

use crate::FormValue;

/// Normalized field kind supported by the question UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Integer,
    Number,
    Boolean,
    Choices,
    Unsupported,
}

/// One offered choice for a question form field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// Reason free-text input could not be parsed for a question form field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FormParseError {
    #[error("enter a whole number")]
    InvalidInteger,
    #[error("enter a number")]
    InvalidNumber,
    #[error("select an offered value")]
    SelectionRequired,
}

/// A field with its normalized type, choices, and presentation metadata. A
/// boolean field offers `true` and `false` as its choices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionField {
    pub name: String,
    pub title: String,
    pub description: Option<String>,
    pub required: bool,
    pub kind: FieldKind,
    pub options: Vec<FieldOption>,
}

impl QuestionField {
    /// Parses free text according to the field's primitive type.
    ///
    /// # Errors
    /// Returns [`FormParseError`] for malformed numbers or a selection-only
    /// field.
    pub fn parse_text(&self, text: String) -> Result<FormValue, FormParseError> {
        match self.kind {
            #[expect(
                clippy::map_err_ignore,
                reason = "the form error is the user-facing validation message"
            )]
            FieldKind::Integer => text
                .trim()
                .parse::<i64>()
                .map(|number| FormValue::Number(serde_json::Number::from(number).into()))
                .map_err(|_| FormParseError::InvalidInteger),
            #[expect(
                clippy::map_err_ignore,
                reason = "the form error is the user-facing validation message"
            )]
            FieldKind::Number => text
                .trim()
                .parse::<serde_json::Number>()
                .map(|number| FormValue::Number(number.into()))
                .map_err(|_| FormParseError::InvalidNumber),
            FieldKind::Text if self.options.is_empty() => Ok(FormValue::Text(text)),
            FieldKind::Boolean | FieldKind::Choices | FieldKind::Text | FieldKind::Unsupported => {
                Err(FormParseError::SelectionRequired)
            }
        }
    }

    /// Checks the primitive type and offered choices before a reply is
    /// accepted.
    #[must_use]
    pub fn accepts(&self, value: &FormValue) -> bool {
        let offered = |value: &str| self.options.iter().any(|option| option.value == value);
        match (self.kind, value) {
            (FieldKind::Boolean, FormValue::Boolean(_))
            | (FieldKind::Number, FormValue::Number(_)) => true,
            (FieldKind::Integer, FormValue::Number(number)) => number.is_i64(),
            (FieldKind::Text, FormValue::Text(text)) => {
                (!self.required || !text.trim().is_empty())
                    && (self.options.is_empty() || offered(text))
            }
            (FieldKind::Choices, FormValue::Choices(values)) => {
                (!self.required || !values.is_empty()) && values.iter().all(|value| offered(value))
            }
            _ => false,
        }
    }
}
