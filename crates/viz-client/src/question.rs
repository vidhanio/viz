//! Shared field validation for interactive harness questions.

use viz_protocol::{FormParseError, FormValue, QuestionField};

#[derive(Debug, thiserror::Error)]
pub enum FieldError {
    #[error("This field is required")]
    Required,
    #[error("Select an offered answer")]
    Invalid,
    #[error(transparent)]
    Parse(#[from] FormParseError),
}

/// Parses typed input. An empty input clears the field so the same validation
/// handles required text, numbers, and multiple selections.
/// # Errors
/// Returns a parse error for malformed or incompatible typed input.
pub fn parse_field_text(
    field: &QuestionField<'_>,
    text: String,
) -> Result<Option<FormValue>, FieldError> {
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(field.parse_text(text)?))
    }
}

/// Checks a field before advancing or submitting.
/// # Errors
/// Returns an error for a missing required answer or an invalid value.
pub fn validate_answer(
    field: &QuestionField<'_>,
    value: Option<&FormValue>,
) -> Result<(), FieldError> {
    match value {
        None if field.required => Err(FieldError::Required),
        Some(FormValue::Choices(values)) if values.is_empty() && field.required => {
            Err(FieldError::Required)
        }
        Some(value) if !field.accepts(value) => Err(FieldError::Invalid),
        _ => Ok(()),
    }
}
