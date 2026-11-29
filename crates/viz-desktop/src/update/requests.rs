//! Resolve pending harness requests and advance structured form steps.

use viz_client::protocol::{
    AnswerRequest, FormParseError, FormValue, HarnessRequestId, RequestAnswer, RequestBody,
    question_fields,
};

use crate::{
    effects::{Effect, ServerEffect},
    model::{Model, requests::pending},
};

#[derive(Debug)]
pub enum RequestMsg {
    Answer(HarnessRequestId, RequestAnswer),
    Finished(HarnessRequestId, Result<(), String>),
    Collapse(HarnessRequestId),
    Back(HarnessRequestId, String),
    Choose(HarnessRequestId, FormValue, bool),
    Next(HarnessRequestId, String),
    /// Text typed into the current step's free-text field, kept in the form
    /// so it survives thread switches and can be rescued if the question
    /// closes unanswered.
    Typed(HarnessRequestId, String),
}

fn answer(model: &mut Model, id: HarnessRequestId, answer: RequestAnswer) -> Vec<Effect> {
    if !model.connected() || model.requests.sending.contains(&id) {
        return Vec::new();
    }
    let Some(thread) = pending(model)
        .find(|request| request.id == id)
        .map(|request| request.thread)
    else {
        return Vec::new();
    };
    model.requests.sending.insert(id);
    vec![Effect::Server(ServerEffect::Answer(AnswerRequest {
        thread,
        request: id,
        answer,
    }))]
}

fn step_back(model: &mut Model, id: HarnessRequestId, text: String) {
    let schema = pending(model).find_map(|request| match &request.body {
        RequestBody::Question { schema, .. } if request.id == id => Some(schema.clone()),
        _ => None,
    });
    if let Some(schema) = schema {
        let steps = question_fields(&schema);
        let form = model.requests.form_mut(id);
        if let Some(field) = steps.get(form.step)
            && field.options.is_empty()
        {
            if text.is_empty() {
                form.raw_inputs.remove(field.name);
            } else {
                form.raw_inputs.insert(field.name.to_owned(), text.clone());
            }
            if text.trim().is_empty() {
                form.fields.remove(field.name);
            } else if let Ok(value) = field.parse_text(text) {
                form.fields.insert(field.name.to_owned(), value);
            } else {
                form.fields.remove(field.name);
            }
        }
    }
    let form = model.requests.form_mut(id);
    form.step = form.step.saturating_sub(1);
    form.error = None;
}

fn record_typed(model: &mut Model, id: HarnessRequestId, text: String) {
    let Some(schema) = pending(model).find_map(|request| match &request.body {
        RequestBody::Question { schema, .. } if request.id == id => Some(schema.clone()),
        _ => None,
    }) else {
        return;
    };
    let steps = question_fields(&schema);
    let form = model.requests.form_mut(id);
    let Some(field) = steps
        .get(form.step)
        .filter(|field| field.options.is_empty())
    else {
        return;
    };
    if text.is_empty() {
        form.raw_inputs.remove(field.name);
    } else {
        form.raw_inputs.insert(field.name.to_owned(), text);
    }
}

pub fn update(model: &mut Model, msg: RequestMsg) -> Vec<Effect> {
    let (id, text, choice, advance) = match msg {
        RequestMsg::Answer(id, value) => return answer(model, id, value),
        RequestMsg::Finished(id, result) => {
            model.requests.sending.remove(&id);
            match result {
                Ok(()) => {
                    model.requests.mark_resolved(id);
                }
                Err(detail) => {
                    return vec![Effect::Toast {
                        title: "Couldn’t answer request".into(),
                        detail: Some(detail),
                        tone: crate::ui::Tone::Danger,
                    }];
                }
            }
            return Vec::new();
        }
        RequestMsg::Collapse(id) => {
            let form = model.requests.form_mut(id);
            form.collapsed = !form.collapsed;
            return Vec::new();
        }
        RequestMsg::Back(id, text) => {
            step_back(model, id, text);
            return Vec::new();
        }
        RequestMsg::Typed(id, text) => {
            record_typed(model, id, text);
            return Vec::new();
        }
        RequestMsg::Choose(id, value, advance) => (id, None, Some(value), advance),
        RequestMsg::Next(id, text) => (id, Some(text), None, true),
    };
    if !model.connected() || model.requests.sending.contains(&id) {
        return Vec::new();
    }
    let Some(schema) = pending(model).find_map(|request| match &request.body {
        RequestBody::Question { schema, .. } if request.id == id => Some(schema.clone()),
        _ => None,
    }) else {
        return Vec::new();
    };
    let steps = question_fields(&schema);
    let form = model.requests.form_mut(id);
    form.error = None;
    if let Some(field) = steps.get(form.step) {
        let name = field.name;
        if let Some(choice) = choice {
            form.fields.insert(name.to_owned(), choice);
        }
        let selectable = !field.options.is_empty();
        if let Some(text) = text.filter(|_| !selectable) {
            if text.is_empty() {
                form.raw_inputs.remove(name);
            } else {
                form.raw_inputs.insert(name.to_owned(), text.clone());
            }
            if text.trim().is_empty() {
                form.fields.remove(name);
            } else {
                match field.parse_text(text) {
                    Ok(value) => {
                        form.fields.insert(name.to_owned(), value);
                    }
                    Err(error) => {
                        form.fields.remove(name);
                        form.error = Some(
                            match error {
                                FormParseError::InvalidInteger => "Enter a whole number.",
                                FormParseError::InvalidNumber => "Enter a number.",
                                FormParseError::SelectionRequired => "Select an offered value.",
                            }
                            .into(),
                        );
                        return Vec::new();
                    }
                }
            }
        }
        if advance
            && field.required
            && form.fields.get(name).is_none_or(
                |value| matches!(value, FormValue::Choices(values) if values.is_empty()),
            )
        {
            form.error = Some("This field is required.".into());
            return Vec::new();
        }
    }
    if !advance {
        return Vec::new();
    }
    if form.step + 1 < steps.len() {
        form.step += 1;
        return Vec::new();
    }
    let fields = form.fields.clone();
    answer(model, id, RequestAnswer::Accept { fields })
}

pub fn reconcile(model: &mut Model) {
    let environment = model.active_env_key();
    if model.requests.environment != environment {
        model.requests = crate::model::requests::Requests {
            environment: environment.to_owned(),
            ..Default::default()
        };
    }
    if !model.connected() {
        model.requests.sending.clear();
    }
}
