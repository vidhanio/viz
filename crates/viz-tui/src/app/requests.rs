use crossterm::event::{KeyCode, KeyEvent};
use viz_client::{
    protocol::{FieldKind, FormValue, HarnessRequestId, RequestAnswer, RequestBody},
    question::{parse_field_text, validate_answer},
};

use super::App;

pub(super) fn request_key(app: &mut App, key: KeyEvent) -> bool {
    let Some(form) = &app.answering else {
        return false;
    };
    let request = form.request;
    if app.core.questions().sending(request) || app.core.online().is_none() {
        return true;
    }
    if key.code == KeyCode::Esc {
        answer(app, request, RequestAnswer::Decline);
        return true;
    }
    let Some(body) = app.request().and_then(|pending| pending.body.inline()) else {
        return false;
    };
    let Some(choices) = request_choices(body, form.field) else {
        let url = matches!(body, RequestBody::Url { .. });
        if key.code != KeyCode::Enter || !key.modifiers.is_empty() {
            return url;
        }
        if url {
            answer(
                app,
                request,
                RequestAnswer::Accept {
                    fields: std::collections::BTreeMap::new(),
                },
            );
        } else {
            let text = app.editor.submit();
            answer_field(app, request, Some(text), None);
        }
        return true;
    };
    choice_key(app, request, key, &choices);
    true
}

fn choice_key(app: &mut App, request: HarnessRequestId, key: KeyEvent, choices: &Choices) {
    let count = choices.labels.len();
    let multiple = choices.multiple;
    let Some(answering) = &mut app.answering else {
        return;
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
            choose(app, request, choices);
        }
    } else if key.code == KeyCode::Enter {
        choose(app, request, choices);
    }
}

fn choose(app: &mut App, request: HarnessRequestId, choices: &Choices) {
    let Some(answering) = &app.answering else {
        return;
    };
    if choices.multiple {
        let chosen = answering.chosen.clone();
        answer_field(app, request, None, Some(FormValue::Choices(chosen)));
    } else if let Some(value) = choices.values.get(answering.selected).cloned() {
        let value = if choices.boolean {
            FormValue::Boolean(value == "true")
        } else {
            FormValue::Text(value)
        };
        answer_field(app, request, None, Some(value));
    }
}

fn answer_field(
    app: &mut App,
    request: HarnessRequestId,
    text: Option<String>,
    value: Option<FormValue>,
) {
    let Some(answering) = &mut app.answering else {
        return;
    };
    let Some(RequestBody::Question { fields, .. }) = app
        .core
        .questions()
        .pending()
        .next()
        .and_then(|pending| pending.body.inline())
    else {
        return;
    };
    let fields: Vec<_> = fields
        .iter()
        .filter(|field| field.kind != FieldKind::Unsupported)
        .collect();
    let Some(field) = fields.get(answering.field) else {
        return;
    };
    let raw = text.clone();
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
            } else {
                answering.values.remove(&field.name);
            }
            answering.error = None;
            if answering.field + 1 == fields.len() {
                answering.submitted = raw;
                let fields = answering.values.clone();
                answer(app, request, RequestAnswer::Accept { fields });
                return;
            }
            answering.field += 1;
            answering.selected = 0;
            answering.chosen.clear();
        }
        Err(error) => {
            answering.error = Some(viz_client::report(&error));
            if let Some(text) = raw {
                app.editor.set_text(text);
            }
        }
    }
}

fn answer(app: &mut App, request: HarnessRequestId, answer: RequestAnswer) {
    app.update_core(viz_client::core::Msg::Action(
        viz_client::action::Action::Answer(request, answer),
    ));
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
