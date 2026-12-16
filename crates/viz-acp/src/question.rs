//! Harness requests for input as viz [`Question`]s, and answers back as ACP
//! responses.

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::{
    ElicitationAcceptAction, ElicitationAction, ElicitationContentValue, ElicitationPropertySchema,
    ElicitationSchema, PermissionOption, PermissionOptionKind, RequestPermissionOutcome,
    SelectedPermissionOutcome,
};
use serde_json::Value;
use viz_protocol::{Question, QuestionAnswer, QuestionField, QuestionFieldKind, RequestId};

/// A `session/request_permission`: one choice among the harness's options.
#[derive(Debug)]
pub struct Permission {
    options: Vec<PermissionOption>,
}

impl Permission {
    /// The single field holding the chosen option's name.
    pub const FIELD: &str = "choice";

    pub const fn new(options: Vec<PermissionOption>) -> Self {
        Self { options }
    }

    pub fn question(&self, title: &str) -> Question {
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

    /// The option `answer` chose. A decline picks the harness's rejection
    /// option; an unanswered question (its reply dropped) cancels.
    pub fn outcome(&self, answer: Option<QuestionAnswer>) -> RequestPermissionOutcome {
        let chosen = match answer {
            None => return RequestPermissionOutcome::Cancelled,
            Some(QuestionAnswer::Accept { fields }) => {
                let choice = fields.get(Self::FIELD).and_then(Value::as_str);
                self.options.iter().find(|option| {
                    choice.is_some_and(|choice| {
                        option.name == choice || option.option_id.0.as_ref() == choice
                    })
                })
            }
            Some(QuestionAnswer::Decline) => self.options.iter().find(|option| {
                matches!(
                    option.kind,
                    PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways
                )
            }),
        };
        chosen.map_or(RequestPermissionOutcome::Cancelled, |option| {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option.option_id.clone(),
            ))
        })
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

    pub fn question(&self, message: String) -> Question {
        let required = self.schema.required.as_deref().unwrap_or_default();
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
                    required: required.contains(id),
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
                let choices = string.enum_values.clone().or_else(|| {
                    string
                        .one_of
                        .as_ref()
                        .map(|options| options.iter().map(|option| option.value.clone()).collect())
                });
                let default = string.default.clone();
                let kind = match choices {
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

    /// The elicitation response for `answer`; an unanswered question cancels.
    pub fn action(&self, answer: Option<QuestionAnswer>) -> ElicitationAction {
        let fields = match answer {
            None => return ElicitationAction::Cancel,
            Some(QuestionAnswer::Decline) => return ElicitationAction::Decline,
            Some(QuestionAnswer::Accept { fields }) => fields,
        };
        let content: BTreeMap<String, ElicitationContentValue> = fields
            .into_iter()
            .filter_map(|(id, value)| {
                let property = self.schema.properties.get(&id)?;
                Some((id, Self::value(property, value)?))
            })
            .collect();
        ElicitationAcceptAction::new().content(content).into()
    }

    /// `value` in the type `property` asks for, read leniently from text.
    fn value(
        property: &ElicitationPropertySchema,
        value: Value,
    ) -> Option<ElicitationContentValue> {
        let text = value.as_str().map(str::trim);
        Some(match property {
            ElicitationPropertySchema::Boolean(_) => {
                ElicitationContentValue::Boolean(value.as_bool().or_else(|| text?.parse().ok())?)
            }
            ElicitationPropertySchema::Integer(_) => {
                ElicitationContentValue::Integer(value.as_i64().or_else(|| text?.parse().ok())?)
            }
            ElicitationPropertySchema::Number(_) => {
                ElicitationContentValue::Number(value.as_f64().or_else(|| text?.parse().ok())?)
            }
            ElicitationPropertySchema::Array(_) => {
                ElicitationContentValue::StringArray(match value {
                    Value::Array(items) => items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect(),
                    Value::String(text) => text
                        .split(',')
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => {
                        return None;
                    }
                })
            }
            ElicitationPropertySchema::String(_) | ElicitationPropertySchema::Other(_) | _ => {
                ElicitationContentValue::String(
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned),
                )
            }
        })
    }
}
