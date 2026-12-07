//! Shared interpretation of primitive ACP elicitation fields.

use serde_json::Value;

use crate::FormValue;

/// Normalized field kind supported by the question UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Integer,
    Number,
    Boolean,
    Choices,
    Unsupported,
}

/// One offered choice for a question form field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldOption<'a> {
    pub value: &'a str,
    pub label: &'a str,
    pub description: Option<&'a str>,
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

/// A field with its normalized type, choices, and presentation metadata.
#[derive(Debug, Clone)]
pub struct QuestionField<'a> {
    pub name: &'a str,
    pub title: &'a str,
    pub description: Option<&'a str>,
    pub required: bool,
    pub kind: FieldKind,
    pub options: Vec<FieldOption<'a>>,
}

/// Interprets the stored ACP schema identically for editing and validation.
///
/// Prefer [`QuestionField::from_schema`]; this free function remains for
/// callers outside the protocol crate.
#[must_use]
pub fn question_fields(schema: &Value) -> Vec<QuestionField<'_>> {
    QuestionField::from_schema(schema)
}

impl FieldKind {
    /// Reads a field's normalized kind from its JSON schema type.
    fn from_schema(field: &Value) -> Self {
        let type_name = match field.get("type") {
            None => return Self::Text,
            Some(Value::String(kind)) => kind.as_str(),
            Some(Value::Array(kinds)) => {
                let mut selected = None;
                for entry in kinds {
                    let Some(kind) = entry.as_str() else {
                        return Self::Unsupported;
                    };
                    if kind == "null" {
                        continue;
                    }
                    if selected.replace(kind).is_some() {
                        return Self::Unsupported;
                    }
                }
                let Some(kind) = selected else {
                    return Self::Unsupported;
                };
                kind
            }
            Some(_) => return Self::Unsupported,
        };
        match type_name {
            "integer" => Self::Integer,
            "number" => Self::Number,
            "boolean" => Self::Boolean,
            "array" => Self::Choices,
            "string" => Self::Text,
            _ => Self::Unsupported,
        }
    }
}

impl<'a> FieldOption<'a> {
    /// Reads the choices a field offers from its JSON schema.
    fn from_schema(field: &'a Value) -> Vec<Self> {
        let source = field.get("items").unwrap_or(field);
        if let Some(variants) = source
            .get("oneOf")
            .or_else(|| source.get("anyOf"))
            .and_then(Value::as_array)
        {
            return variants
                .iter()
                .filter_map(|variant| {
                    let value = variant.get("const")?.as_str()?;
                    Some(Self {
                        value,
                        label: variant
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or(value),
                        description: variant.get("description").and_then(Value::as_str),
                    })
                })
                .collect();
        }
        source
            .get("enum")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(index, value)| {
                let value = value.as_str()?;
                let label = source
                    .get("enumNames")
                    .and_then(|names| names.get(index))
                    .and_then(Value::as_str)
                    .unwrap_or(value);
                Some(Self {
                    value,
                    label,
                    description: None,
                })
            })
            .collect()
    }
}

impl<'a> QuestionField<'a> {
    /// Interprets the stored ACP schema identically for editing and validation.
    #[must_use]
    pub fn from_schema(schema: &'a Value) -> Vec<Self> {
        schema
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, field)| {
                let mut kind = FieldKind::from_schema(field);
                let options = match kind {
                    FieldKind::Boolean => vec![
                        FieldOption {
                            value: "true",
                            label: "Yes",
                            description: None,
                        },
                        FieldOption {
                            value: "false",
                            label: "No",
                            description: None,
                        },
                    ],
                    FieldKind::Text | FieldKind::Choices => FieldOption::from_schema(field),
                    FieldKind::Integer | FieldKind::Number | FieldKind::Unsupported => Vec::new(),
                };
                if kind == FieldKind::Choices && options.is_empty() {
                    kind = FieldKind::Unsupported;
                }
                Self {
                    name,
                    title: field.get("title").and_then(Value::as_str).unwrap_or(name),
                    description: field.get("description").and_then(Value::as_str),
                    required: schema
                        .get("required")
                        .and_then(Value::as_array)
                        .is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(name))),
                    kind,
                    options,
                }
            })
            .collect()
    }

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
                .map(serde_json::Number::from)
                .map(FormValue::Number)
                .map_err(|_| FormParseError::InvalidInteger),
            #[expect(
                clippy::map_err_ignore,
                reason = "the form error is the user-facing validation message"
            )]
            FieldKind::Number => text
                .trim()
                .parse::<serde_json::Number>()
                .map(FormValue::Number)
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
