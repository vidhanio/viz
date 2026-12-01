//! Answering a harness's permission requests and questions.

use crossterm::event::{KeyCode, KeyEvent};
use viz_client::protocol::{
    AnswerRequest, FieldKind, FormValue, RequestAnswer, RequestBody, RunRequest, ThreadId,
    question_fields,
};

use super::{App, Effect, Job};

impl App {
    /// Handles a key while a request waits; `false` passes it to the editor
    /// for typing a free-text answer.
    pub(super) fn request_key(&mut self, key: KeyEvent) -> bool {
        let (Some(request), Some(thread)) = (self.request().cloned(), self.thread) else {
            self.answering = None;
            return false;
        };
        let Some(answering) = &mut self.answering else {
            return false;
        };
        let choices = request_choices(&request, answering.field);
        let typing = choices.is_none();
        match key.code {
            KeyCode::Esc => {
                match request.body {
                    RequestBody::Question { .. } => {
                        self.answer(thread, &request, RequestAnswer::Decline);
                    }
                    RequestBody::Permission { .. } => self.stop(),
                }
                return true;
            }
            _ if typing => {
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let text = self.editor.submit();
                    self.answer_field(thread, &request, Some(text), None);
                    return true;
                }
                return false;
            }
            _ => {}
        }
        let count = choices.as_ref().map_or(0, Choices::len);
        let multiple = choices.as_ref().is_some_and(|choices| choices.multiple);
        match key.code {
            KeyCode::Up => answering.selected = answering.selected.saturating_sub(1),
            KeyCode::Down => {
                answering.selected = (answering.selected + 1).min(count.saturating_sub(1));
            }
            KeyCode::Char(' ') if multiple => {
                if let Some(value) = choices
                    .as_ref()
                    .and_then(|choices| choices.values.get(answering.selected))
                {
                    if let Some(at) = answering.chosen.iter().position(|chosen| chosen == value) {
                        answering.chosen.remove(at);
                    } else {
                        answering.chosen.push(value.clone());
                    }
                }
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = usize::from(digit as u8 - b'1');
                if index < count {
                    answering.selected = index;
                    self.choose(thread, &request);
                }
            }
            KeyCode::Enter => self.choose(thread, &request),
            _ => {}
        }
        true
    }

    pub(super) fn choose(&mut self, thread: ThreadId, request: &RunRequest) {
        let Some(answering) = &self.answering else {
            return;
        };
        match &request.body {
            RequestBody::Permission { options, .. } => {
                if let Some(option) = options.get(answering.selected) {
                    let answer = RequestAnswer::Permission {
                        option: option.id.clone(),
                    };
                    self.answer(thread, request, answer);
                }
            }
            RequestBody::Question { .. } => {
                let Some(choices) = request_choices(request, answering.field) else {
                    return;
                };
                if choices.multiple {
                    let chosen = answering.chosen.clone();
                    self.answer_field(thread, request, None, Some(FormValue::Choices(chosen)));
                } else if let Some(value) = choices.values.get(answering.selected).cloned() {
                    let value = if choices.boolean {
                        FormValue::Boolean(value == "true")
                    } else {
                        FormValue::Text(value)
                    };
                    self.answer_field(thread, request, None, Some(value));
                }
            }
        }
    }

    /// Records one question field and sends the answer after the last.
    pub(super) fn answer_field(
        &mut self,
        thread: ThreadId,
        request: &RunRequest,
        text: Option<String>,
        value: Option<FormValue>,
    ) {
        let RequestBody::Question { schema, .. } = &request.body else {
            return;
        };
        let fields: Vec<_> = question_fields(schema)
            .into_iter()
            .filter(|field| field.kind != FieldKind::Unsupported)
            .collect();
        let Some(answering) = &mut self.answering else {
            return;
        };
        let Some(field) = fields.get(answering.field) else {
            return;
        };
        let value = match (value, text) {
            (Some(value), _) => Ok(value),
            (None, Some(text)) if text.trim().is_empty() && !field.required => {
                answering.field += 1;
                Err(None)
            }
            (None, Some(text)) => field
                .parse_text(text)
                .map_err(|error| Some(error.to_string())),
            (None, None) => Err(None),
        };
        match value {
            Ok(value) if field.accepts(&value) => {
                answering.values.insert(field.name.to_owned(), value);
                answering.field += 1;
                answering.error = None;
            }
            Ok(_) => answering.error = Some("That answer isn’t allowed".to_owned()),
            Err(error) => answering.error = error,
        }
        answering.selected = 0;
        answering.chosen.clear();
        if answering.field >= fields.len() {
            let fields = std::mem::take(&mut answering.values);
            self.answer(thread, request, RequestAnswer::Accept { fields });
        }
    }

    pub(super) fn answer(&mut self, thread: ThreadId, request: &RunRequest, answer: RequestAnswer) {
        self.effects.push(Effect::Job(Job::Answer(AnswerRequest {
            thread,
            request: request.id,
            answer,
        })));
        self.answering = None;
    }
}

/// The choices of a permission or a question field, or `None` for a field
/// answered by typing.
#[derive(Debug)]
pub struct Choices {
    pub labels: Vec<String>,
    pub values: Vec<String>,
    pub multiple: bool,
    pub boolean: bool,
}

impl Choices {
    pub const fn len(&self) -> usize {
        self.labels.len()
    }
}

pub fn request_choices(request: &RunRequest, field: usize) -> Option<Choices> {
    match &request.body {
        RequestBody::Permission { options, .. } => Some(Choices {
            labels: options.iter().map(|option| option.label.clone()).collect(),
            values: options.iter().map(|option| option.id.clone()).collect(),
            multiple: false,
            boolean: false,
        }),
        RequestBody::Question { schema, .. } => {
            let fields: Vec<_> = question_fields(schema)
                .into_iter()
                .filter(|field| field.kind != FieldKind::Unsupported)
                .collect();
            let field = fields.get(field)?;
            (!field.options.is_empty()).then(|| Choices {
                labels: field
                    .options
                    .iter()
                    .map(|option| option.label.to_owned())
                    .collect(),
                values: field
                    .options
                    .iter()
                    .map(|option| option.value.to_owned())
                    .collect(),
                multiple: field.kind == FieldKind::Choices,
                boolean: field.kind == FieldKind::Boolean,
            })
        }
    }
}
