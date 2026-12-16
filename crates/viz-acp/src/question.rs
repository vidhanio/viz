//! Harness requests for input as viz [`Question`]s, and validated answers
//! back as ACP responses.

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::{
    CreateElicitationResponse, ElicitationAcceptAction, ElicitationAction, ElicitationContentValue,
    ElicitationPropertySchema, ElicitationSchema, PermissionOption, PermissionOptionKind,
    RequestPermissionOutcome, RequestPermissionResponse, SelectedPermissionOutcome,
};
use serde_json::Value;
use tokio::sync::oneshot;
use viz_protocol::{Question, QuestionAnswer, QuestionField, QuestionFieldKind, RequestId};

/// A question the harness is waiting on.
///
/// [`answer`](Self::answer) it once the user has. Dropping it unanswered
/// tells the harness the question was cancelled, as cancelling the turn does;
/// to refuse, answer [`QuestionAnswer::Decline`] instead.
#[derive(Debug)]
pub struct PendingQuestion {
    question: Question,
    reply: Reply,
}

/// An answer a question cannot take. It carries the question back, so it
/// can be asked again.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct InvalidAnswer {
    /// The question, still waiting for a valid answer.
    pub pending: Box<PendingQuestion>,
    /// What is wrong with the answer.
    pub reason: String,
}

/// Where a validated answer goes, as the ACP response it becomes.
#[derive(Debug)]
enum Reply {
    Permission(Permission, oneshot::Sender<RequestPermissionResponse>),
    Form(Form, oneshot::Sender<CreateElicitationResponse>),
}

impl PendingQuestion {
    /// A question for permission request `permission` about `title`, and
    /// where its response arrives.
    #[must_use]
    pub(crate) fn permission(
        permission: Permission,
        title: &str,
    ) -> (Self, oneshot::Receiver<RequestPermissionResponse>) {
        let (sender, receiver) = oneshot::channel();
        let question = permission.question(title);
        let reply = Reply::Permission(permission, sender);
        (Self { question, reply }, receiver)
    }

    /// A question for form elicitation `form`, and where its response arrives.
    #[must_use]
    pub(crate) fn form(
        form: Form,
        message: String,
    ) -> (Self, oneshot::Receiver<CreateElicitationResponse>) {
        let (sender, receiver) = oneshot::channel();
        let question = form.question(message);
        let reply = Reply::Form(form, sender);
        (Self { question, reply }, receiver)
    }

    /// What to show the user.
    #[must_use]
    pub const fn question(&self) -> &Question {
        &self.question
    }

    /// Answers the harness.
    ///
    /// An answer to a question the harness has since withdrawn is discarded.
    ///
    /// # Errors
    ///
    /// Returns the question back when `answer` leaves out a required field
    /// or gives a field a value it cannot take.
    pub fn answer(self, answer: QuestionAnswer) -> Result<(), InvalidAnswer> {
        let Self { question, reply } = self;
        let (reason, reply) = match reply {
            Reply::Permission(permission, sender) => match permission.response(answer) {
                Ok(response) => {
                    Self::deliver(sender, response);
                    return Ok(());
                }
                Err(reason) => (reason, Reply::Permission(permission, sender)),
            },
            Reply::Form(form, sender) => match form.response(answer) {
                Ok(response) => {
                    Self::deliver(sender, response);
                    return Ok(());
                }
                Err(reason) => (reason, Reply::Form(form, sender)),
            },
        };
        Err(InvalidAnswer {
            pending: Box::new(Self { question, reply }),
            reason,
        })
    }

    fn deliver<T>(sender: oneshot::Sender<T>, response: T) {
        if sender.send(response).is_err() {
            tracing::debug!("answer discarded: the harness withdrew its question");
        }
    }
}

/// A `session/request_permission`: one choice among the harness's options.
#[derive(Debug)]
pub struct Permission {
    options: Vec<PermissionOption>,
}

impl Permission {
    /// The single field holding the chosen option's name.
    pub const FIELD: &str = "choice";

    /// The response when the question is cancelled.
    pub fn cancelled() -> RequestPermissionResponse {
        RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
    }

    pub const fn new(options: Vec<PermissionOption>) -> Self {
        Self { options }
    }

    fn question(&self, title: &str) -> Question {
        let default = self
            .options
            .iter()
            .find(|option| option.kind == PermissionOptionKind::AllowOnce)
            .or_else(|| self.options.first())
            .map(|option| option.name.clone());
        Question {
            id: RequestId::new(),
            message: format!("Allow {title}?"),
            fields: vec![QuestionField {
                id: Self::FIELD.to_owned(),
                label: "Choice".to_owned(),
                description: None,
                kind: QuestionFieldKind::Select {
                    options: self
                        .options
                        .iter()
                        .map(|option| option.name.clone())
                        .collect(),
                    default,
                },
                required: true,
            }],
        }
    }

    /// The option `answer` chose, by name or id. A decline rejects this once
    /// when the harness offers that, and otherwise cancels: a lasting
    /// rejection is only ever chosen explicitly.
    fn response(&self, answer: QuestionAnswer) -> Result<RequestPermissionResponse, String> {
        let chosen = match answer {
            QuestionAnswer::Decline => self
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::RejectOnce),
            QuestionAnswer::Accept { fields } => {
                let choice = fields.get(Self::FIELD).and_then(Value::as_str);
                let chosen = self.options.iter().find(|option| {
                    choice.is_some_and(|choice| {
                        option.name == choice || option.option_id.0.as_ref() == choice
                    })
                });
                let names = || {
                    let names: Vec<&str> = (self.options.iter())
                        .map(|option| option.name.as_str())
                        .collect();
                    format!("choose one of: {}", names.join(", "))
                };
                Some(chosen.ok_or_else(names)?)
            }
        };
        Ok(chosen.map_or_else(Self::cancelled, |option| {
            RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(option.option_id.clone()),
            ))
        }))
    }
}

/// A form-mode `elicitation/create`: one field per schema property.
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
        Question {
            id: RequestId::new(),
            message,
            fields,
        }
    }

    /// The title, description, and input kind of one property.
    fn field(
        property: &ElicitationPropertySchema,
    ) -> (Option<&String>, Option<&String>, QuestionFieldKind) {
        match property {
            ElicitationPropertySchema::String(string) => {
                let default = string.default.clone();
                let kind = Self::choices(property).map_or_else(
                    || QuestionFieldKind::Text {
                        default: default.clone(),
                    },
                    |options| QuestionFieldKind::Select {
                        options,
                        default: default.clone(),
                    },
                );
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

    /// The values a string property is limited to, if any.
    fn choices(property: &ElicitationPropertySchema) -> Option<Vec<String>> {
        let ElicitationPropertySchema::String(string) = property else {
            return None;
        };
        string.enum_values.clone().or_else(|| {
            let options = string.one_of.as_ref()?;
            Some(options.iter().map(|option| option.value.clone()).collect())
        })
    }

    /// The response when the question is cancelled.
    pub fn cancelled() -> CreateElicitationResponse {
        CreateElicitationResponse::new(ElicitationAction::Cancel)
    }

    /// The elicitation response for `answer`, once every required field has
    /// a value and every value fits its property.
    fn response(&self, answer: QuestionAnswer) -> Result<CreateElicitationResponse, String> {
        let fields = match answer {
            QuestionAnswer::Decline => {
                return Ok(CreateElicitationResponse::new(ElicitationAction::Decline));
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

    /// `value` in the type `property` asks for, read leniently from text, or
    /// what was expected instead.
    fn value(
        property: &ElicitationPropertySchema,
        value: &Value,
    ) -> Result<ElicitationContentValue, String> {
        let text = value.as_str().map(str::trim);
        let converted = match property {
            ElicitationPropertySchema::Boolean(_) => value
                .as_bool()
                .or_else(|| text?.parse().ok())
                .map(ElicitationContentValue::Boolean),
            ElicitationPropertySchema::Integer(_) => value
                .as_i64()
                .or_else(|| text?.parse().ok())
                .map(ElicitationContentValue::Integer),
            ElicitationPropertySchema::Number(_) => value
                .as_f64()
                .or_else(|| text?.parse().ok())
                .map(ElicitationContentValue::Number),
            ElicitationPropertySchema::Array(_) => match value {
                Value::Array(items) => Some(
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect(),
                ),
                Value::String(text) => Some(
                    text.split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect(),
                ),
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
            }
            .map(ElicitationContentValue::StringArray),
            ElicitationPropertySchema::String(_) | ElicitationPropertySchema::Other(_) | _ => {
                let text = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                match Self::choices(property) {
                    Some(choices) if !choices.contains(&text) => {
                        return Err(format!("one of: {}", choices.join(", ")));
                    }
                    Some(_) | None => Some(ElicitationContentValue::String(text)),
                }
            }
        };
        converted.ok_or_else(|| {
            match property {
                ElicitationPropertySchema::Boolean(_) => "true or false",
                ElicitationPropertySchema::Integer(_) => "a whole number",
                ElicitationPropertySchema::Number(_) => "a number",
                ElicitationPropertySchema::Array(_)
                | ElicitationPropertySchema::String(_)
                | ElicitationPropertySchema::Other(_)
                | _ => "a list of text",
            }
            .to_owned()
        })
    }
}
