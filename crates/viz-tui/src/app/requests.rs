use crossterm::event::{KeyCode, KeyEvent};
use viz_client::{
    protocol::{
        AnswerRequest, FieldKind, FormValue, RequestAnswer, RequestBody, RunRequest, ThreadId,
    },
    question::{parse_field_text, validate_answer},
};

use super::App;

pub(super) fn request_key(app: &mut App, key: KeyEvent) -> bool {
    let (Some(request), Some(thread)) = (app.request().cloned(), app.core.thread()) else {
        app.answering = None;
        return false;
    };
    if app
        .answering
        .as_ref()
        .is_some_and(|answering| matches!(answering.body, RequestBody::Url { .. }))
    {
        return url_request_key(app, thread, &request, key);
    }
    let choices = app
        .answering
        .as_ref()
        .and_then(|answering| request_choices(&answering.body, answering.field));
    let Some(choices) = choices else {
        if key.code == KeyCode::Esc {
            answer(app, thread, &request, RequestAnswer::Decline);
            return true;
        }
        if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            let text = app.editor.submit();
            answer_field(app, thread, &request, Some(text), None);
            return true;
        }
        return false;
    };
    if key.code == KeyCode::Esc {
        answer(app, thread, &request, RequestAnswer::Decline);
        return true;
    }
    let count = choices.labels.len();
    let multiple = choices.multiple;
    let Some(answering) = &mut app.answering else {
        return false;
    };
    if key.code == KeyCode::Up {
        answering.selected = answering.selected.saturating_sub(1);
    } else if key.code == KeyCode::Down {
        answering.selected = (answering.selected + 1).min(count.saturating_sub(1));
    } else if key.code == KeyCode::Char(' ') && multiple {
        if let Some(value) = choices.values.get(answering.selected) {
            if let Some(at) = answering.chosen.iter().position(|chosen| chosen == value) {
                answering.chosen.remove(at);
            } else {
                answering.chosen.push(value.clone());
            }
        }
    } else if let KeyCode::Char(digit @ '1'..='9') = key.code {
        let index = usize::from(digit as u8 - b'1');
        if index < count {
            answering.selected = index;
            choose(app, thread, &request);
        }
    } else if key.code == KeyCode::Enter {
        choose(app, thread, &request);
    }
    true
}

fn url_request_key(app: &mut App, thread: ThreadId, request: &RunRequest, key: KeyEvent) -> bool {
    if key.code == KeyCode::Esc {
        answer(app, thread, request, RequestAnswer::Decline);
    } else if key.code == KeyCode::Enter && key.modifiers.is_empty() {
        answer(
            app,
            thread,
            request,
            RequestAnswer::Accept {
                fields: std::collections::BTreeMap::new(),
            },
        );
    }
    true
}

pub(super) fn choose(app: &mut App, thread: ThreadId, request: &RunRequest) {
    let Some(answering) = &app.answering else {
        return;
    };
    let Some(choices) = request_choices(&answering.body, answering.field) else {
        return;
    };
    if choices.multiple {
        let chosen = answering.chosen.clone();
        answer_field(app, thread, request, None, Some(FormValue::Choices(chosen)));
    } else if let Some(value) = choices.values.get(answering.selected).cloned() {
        let value = if choices.boolean {
            FormValue::Boolean(value == "true")
        } else {
            FormValue::Text(value)
        };
        answer_field(app, thread, request, None, Some(value));
    }
}

pub(super) fn answer_field(
    app: &mut App,
    thread: ThreadId,
    request: &RunRequest,
    text: Option<String>,
    value: Option<FormValue>,
) {
    let Some(answering) = &mut app.answering else {
        return;
    };
    let RequestBody::Question { fields, .. } = &answering.body else {
        return;
    };
    let fields: Vec<_> = fields
        .iter()
        .filter(|field| field.kind != FieldKind::Unsupported)
        .collect();
    let Some(field) = fields.get(answering.field) else {
        return;
    };
    let value = text
        .map_or(Ok(value), |text| parse_field_text(field, text))
        .and_then(|value| {
            validate_answer(field, value.as_ref())?;
            Ok(value)
        });
    match value {
        Ok(value) => {
            if let Some(value) = value {
                answering.values.insert(field.name.clone(), value);
            }
            answering.field += 1;
            answering.error = None;
        }
        Err(error) => answering.error = Some(viz_client::report(&error)),
    }
    answering.selected = 0;
    answering.chosen.clear();
    if answering.field >= fields.len() {
        let fields = std::mem::take(&mut answering.values);
        answer(app, thread, request, RequestAnswer::Accept { fields });
    }
}

pub(super) fn answer(app: &mut App, thread: ThreadId, request: &RunRequest, answer: RequestAnswer) {
    app.done_request(
        "answer the request",
        AnswerRequest {
            thread,
            request: request.id,
            answer,
            on_behalf_of: None,
        },
    );
    app.answering = None;
}

#[derive(Debug)]
pub struct Choices {
    pub labels: Vec<String>,
    pub values: Vec<String>,
    pub multiple: bool,
    pub boolean: bool,
}

pub fn request_choices(body: &RequestBody, field: usize) -> Option<Choices> {
    let RequestBody::Question { fields, .. } = body else {
        return None;
    };
    let fields: Vec<_> = fields
        .iter()
        .filter(|field| field.kind != FieldKind::Unsupported)
        .collect();
    let field = fields.get(field)?;
    (!field.options.is_empty()).then(|| Choices {
        labels: field
            .options
            .iter()
            .map(|option| option.label.clone())
            .collect(),
        values: field
            .options
            .iter()
            .map(|option| option.value.clone())
            .collect(),
        multiple: field.kind == FieldKind::Choices,
        boolean: field.kind == FieldKind::Boolean,
    })
}
