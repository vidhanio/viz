//! Harness requests for input as viz [`Question`]s, validated answers back.
use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::{
    CreateElicitationResponse, ElicitationAcceptAction, ElicitationAction, ElicitationContentValue,
    ElicitationPropertySchema, ElicitationSchema, PermissionOption, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionResponse, SelectedPermissionOutcome, ToolKind,
};
use serde_json::Value;
use tokio::sync::oneshot;
use viz_protocol::{
    AccessMode, Question, QuestionAnswer, QuestionField, QuestionFieldKind, QuestionOption,
    RequestId,
};
/// A question the harness is waiting on. Dropping it cancels it; answer
/// [`QuestionAnswer::Decline`] or [`QuestionAnswer::Cancel`] to refuse it.
///
/// Validation covers required fields, primitive types, and choices, not
/// arbitrary JSON Schema constraints.
#[derive(Debug)]
pub struct PendingQuestion {
    question: Question,
    form: Form,
    sender: oneshot::Sender<CreateElicitationResponse>,
}
/// An answer a question cannot take, carrying the question back for retry.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct InvalidAnswer {
    pub pending: Box<PendingQuestion>,
    pub reason: String,
}
impl PendingQuestion {
    #[must_use]
    pub(crate) fn form(
        form: Form,
        message: String,
    ) -> (Self, oneshot::Receiver<CreateElicitationResponse>) {
        let (sender, receiver) = oneshot::channel();
        let question = form.question(message);
        let pending = Self {
            question,
            form,
            sender,
        };
        (pending, receiver)
    }

    /// What to show the user.
    #[must_use]
    pub const fn question(&self) -> &Question {
        &self.question
    }

    /// Answers the harness, or returns the question back with why not.
    ///
    /// # Errors
    ///
    /// Returns the question when the answer is incomplete, has a wrong value,
    /// or does not choose a listed option by its ID.
    pub fn answer(self, answer: QuestionAnswer) -> Result<(), InvalidAnswer> {
        match self.form.response(answer) {
            Ok(response) => {
                if self.sender.send(response).is_err() {
                    tracing::debug!("answer discarded: the harness withdrew its question");
                }
                Ok(())
            }
            Err(reason) => Err(InvalidAnswer {
                pending: Box::new(self),
                reason,
            }),
        }
    }
}
/// A harness permission request, answered from the thread's access mode
/// rather than by a person.
#[derive(Debug)]
pub struct Permission {
    options: Vec<PermissionOption>,
    kind: Option<ToolKind>,
}
impl Permission {
    pub const fn new(options: Vec<PermissionOption>, kind: Option<ToolKind>) -> Self {
        Self { options, kind }
    }

    /// Whether `access` lets the harness run the tool: everything under full
    /// access, only reading, searching, fetching, or thinking when read-only.
    pub const fn allowed(&self, access: AccessMode) -> bool {
        match access {
            AccessMode::FullAccess => true,
            AccessMode::ReadOnly => matches!(
                self.kind,
                Some(ToolKind::Read | ToolKind::Search | ToolKind::Fetch | ToolKind::Think)
            ),
        }
    }

    /// Allows once (else always) when `access` permits the tool and rejects
    /// once (else always) when it does not; cancels when the harness offers
    /// neither.
    pub fn response(&self, access: AccessMode) -> RequestPermissionResponse {
        let preferred: [PermissionOptionKind; 2] = if self.allowed(access) {
            [
                PermissionOptionKind::AllowOnce,
                PermissionOptionKind::AllowAlways,
            ]
        } else {
            [
                PermissionOptionKind::RejectOnce,
                PermissionOptionKind::RejectAlways,
            ]
        };
        preferred
            .iter()
            .find_map(|kind| self.options.iter().find(|option| option.kind == *kind))
            .map_or_else(
                || RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled),
                |option| {
                    RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                        SelectedPermissionOutcome::new(option.option_id.clone()),
                    ))
                },
            )
    }
}
#[derive(Debug)]
pub struct Form {
    schema: ElicitationSchema,
}
impl Form {
    pub const fn new(schema: ElicitationSchema) -> Self {
        Self { schema }
    }

    fn required(&self) -> &[String] {
        self.schema.required.as_deref().unwrap_or_default()
    }

    fn question(&self, message: String) -> Question {
        let fields = self
            .schema
            .properties
            .iter()
            .map(|(id, property)| {
                let (title, description, kind) = Self::field(property);
                QuestionField {
                    id: id.clone(),
                    label: title.unwrap_or(id).clone(),
                    description: description.cloned(),
                    kind,
                    required: self.required().contains(id),
                }
            })
            .collect();
        Question::Form {
            id: RequestId::new(),
            message,
            fields,
        }
    }

    fn field(
        property: &ElicitationPropertySchema,
    ) -> (Option<&String>, Option<&String>, QuestionFieldKind) {
        match property {
            ElicitationPropertySchema::String(string) => {
                let default = string.default.clone();
                let kind = match Self::choices(property) {
                    Some(options) => QuestionFieldKind::Select { options, default },
                    None => QuestionFieldKind::Text { default },
                };
                (string.title.as_ref(), string.description.as_ref(), kind)
            }
            ElicitationPropertySchema::Boolean(boolean) => (
                boolean.title.as_ref(),
                boolean.description.as_ref(),
                QuestionFieldKind::Boolean {
                    default: boolean.default,
                },
            ),
            ElicitationPropertySchema::Number(number) => (
                number.title.as_ref(),
                number.description.as_ref(),
                QuestionFieldKind::Text {
                    default: number.default.map(|default| default.to_string()),
                },
            ),
            ElicitationPropertySchema::Integer(integer) => (
                integer.title.as_ref(),
                integer.description.as_ref(),
                QuestionFieldKind::Text {
                    default: integer.default.map(|default| default.to_string()),
                },
            ),
            ElicitationPropertySchema::Array(array) => (
                array.title.as_ref(),
                array.description.as_ref(),
                QuestionFieldKind::Text {
                    default: array.default.as_ref().map(|default| default.join(", ")),
                },
            ),
            ElicitationPropertySchema::Other(_) | _ => {
                (None, None, QuestionFieldKind::Text { default: None })
            }
        }
    }

    fn choices(property: &ElicitationPropertySchema) -> Option<Vec<QuestionOption>> {
        let ElicitationPropertySchema::String(string) = property else {
            return None;
        };
        if let Some(values) = &string.enum_values {
            return Some(
                values
                    .iter()
                    .map(|value| QuestionOption {
                        id: value.clone(),
                        label: value.clone(),
                    })
                    .collect(),
            );
        }
        let options = string.one_of.as_ref()?;
        Some(
            options
                .iter()
                .map(|option| QuestionOption {
                    id: option.value.clone(),
                    label: if option.title.is_empty() {
                        option.value.clone()
                    } else {
                        option.title.clone()
                    },
                })
                .collect(),
        )
    }

    pub fn cancelled() -> CreateElicitationResponse {
        CreateElicitationResponse::new(ElicitationAction::Cancel)
    }

    fn response(&self, answer: QuestionAnswer) -> Result<CreateElicitationResponse, String> {
        let fields = match answer {
            QuestionAnswer::Decline => {
                return Ok(CreateElicitationResponse::new(ElicitationAction::Decline));
            }
            QuestionAnswer::Cancel => {
                return Ok(CreateElicitationResponse::new(ElicitationAction::Cancel));
            }
            QuestionAnswer::Accept { fields } => fields,
        };
        let mut content = BTreeMap::new();
        for (id, property) in &self.schema.properties {
            let label = Self::field(property).0.unwrap_or(id);
            let value = fields.get(id).filter(|value| {
                !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty())
            });
            let Some(value) = value else {
                if self.required().contains(id) {
                    return Err(format!("{label} is required"));
                }
                continue;
            };
            let value = Self::value(property, value)
                .map_err(|expected| format!("{label} must be {expected}"))?;
            content.insert(id.clone(), value);
        }
        let action = ElicitationAction::from(ElicitationAcceptAction::new().content(content));
        Ok(CreateElicitationResponse::new(action))
    }

    fn value(
        property: &ElicitationPropertySchema,
        value: &Value,
    ) -> Result<ElicitationContentValue, String> {
        let text = value.as_str().map(str::trim);
        match property {
            ElicitationPropertySchema::Boolean(_) => value
                .as_bool()
                .or_else(|| text.and_then(|text| text.parse().ok()))
                .map(ElicitationContentValue::Boolean)
                .ok_or_else(|| "true or false".to_owned()),
            ElicitationPropertySchema::Integer(_) => value
                .as_i64()
                .or_else(|| text.and_then(|text| text.parse().ok()))
                .map(ElicitationContentValue::Integer)
                .ok_or_else(|| "a whole number".to_owned()),
            ElicitationPropertySchema::Number(_) => value
                .as_f64()
                .or_else(|| text.and_then(|text| text.parse().ok()))
                .filter(|number| number.is_finite())
                .map(ElicitationContentValue::Number)
                .ok_or_else(|| "a finite number".to_owned()),
            ElicitationPropertySchema::Array(_) => {
                let items = match value {
                    Value::Array(items) => items
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .map(|items| items.into_iter().map(str::to_owned).collect()),
                    Value::String(text) => Some(
                        text.split(',')
                            .map(str::trim)
                            .filter(|item| !item.is_empty())
                            .map(str::to_owned)
                            .collect(),
                    ),
                    Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
                };
                items
                    .map(ElicitationContentValue::StringArray)
                    .ok_or_else(|| "a list of text".to_owned())
            }
            ElicitationPropertySchema::String(_) | ElicitationPropertySchema::Other(_) | _ => {
                let Some(text) = value.as_str() else {
                    return Err("text".to_owned());
                };
                match Self::choices(property) {
                    Some(choices) if !choices.iter().any(|choice| choice.id == text) => {
                        let labels: Vec<&str> =
                            choices.iter().map(|choice| choice.label.as_str()).collect();
                        Err(format!("one of: {}", labels.join(", ")))
                    }
                    Some(_) | None => Ok(ElicitationContentValue::String(text.to_owned())),
                }
            }
        }
    }
}
