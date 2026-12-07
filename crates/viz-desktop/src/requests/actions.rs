//! Direct harness request form and RPC methods on [`Desktop`].

use rune::Tx;
use viz_client::{
    protocol::{
        AnswerRequest, FormValue, HarnessRequestId, RequestAnswer, RequestBody, question_fields,
    },
    question::{parse_field_text, validate_answer},
};

use crate::{app::Desktop, state::requests::pending};

enum StepInput {
    Text(String),
    Choice { value: FormValue, advance: bool },
}

impl Desktop {
    /// Submits an answer to a pending harness request directly over
    /// `viz-client`.
    pub fn answer_request(
        &mut self,
        id: HarnessRequestId,
        answer: RequestAnswer,
        mut tx: Option<&mut Tx>,
    ) {
        if !self.model.connected() || self.model.requests.sending.contains(&id) {
            return;
        }
        let Some(thread) = pending(&self.model)
            .find(|request| request.id == id)
            .map(|request| request.thread)
        else {
            return;
        };
        self.model.requests.sending.insert(id);
        let params = AnswerRequest {
            thread,
            on_behalf_of: None,
            request: id,
            answer,
        };
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request(&params).await },
            move |desktop, tx, res| {
                desktop.model.requests.sending.remove(&id);
                match res {
                    Ok(_) => desktop.model.requests.mark_resolved(id),
                    Err(err) if !matches!(err, viz_client::Error::Closed(_)) => {
                        desktop.show_toast(
                            tx,
                            "Couldn’t answer request",
                            Some(viz_client::report(&err)),
                            crate::ui::Tone::Danger,
                        );
                    }
                    Err(_) => {}
                }
            },
        );
        if !sent {
            self.model.requests.sending.remove(&id);
            if let Some(tx) = tx.as_deref_mut() {
                self.show_toast(
                    tx,
                    "Couldn’t answer request",
                    Some("Offline".into()),
                    crate::ui::Tone::Danger,
                );
            }
        }
        self.finish_mutation(tx, true);
    }

    pub fn toggle_request_collapse(&mut self, id: HarnessRequestId, tx: &mut Tx) {
        let form = self.model.requests.form_mut(id);
        form.collapsed = !form.collapsed;
        self.finish_mutation(Some(tx), true);
    }

    pub fn request_back(&mut self, id: HarnessRequestId, text: String, tx: &mut Tx) {
        if let Some(schema) = question_schema(&self.model, id) {
            let steps = question_fields(&schema);
            let form = self.model.requests.form_mut(id);
            if let Some(field) = steps.get(form.step)
                && field.options.is_empty()
            {
                if text.is_empty() {
                    form.raw_inputs.remove(field.name);
                } else {
                    form.raw_inputs.insert(field.name.to_owned(), text.clone());
                }
                if let Ok(Some(value)) = parse_field_text(field, text) {
                    form.fields.insert(field.name.to_owned(), value);
                } else {
                    form.fields.remove(field.name);
                }
            }
        }
        let form = self.model.requests.form_mut(id);
        form.step = form.step.saturating_sub(1);
        form.error = None;
        self.finish_mutation(Some(tx), true);
    }

    pub fn request_typed(&mut self, id: HarnessRequestId, text: String, tx: &mut Tx) {
        let Some(schema) = question_schema(&self.model, id) else {
            return;
        };
        let steps = question_fields(&schema);
        let form = self.model.requests.form_mut(id);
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
        self.finish_mutation(Some(tx), true);
    }

    pub fn request_choose(
        &mut self,
        id: HarnessRequestId,
        value: FormValue,
        advance: bool,
        tx: &mut Tx,
    ) {
        self.step_question(id, StepInput::Choice { value, advance }, tx);
    }

    pub fn request_next(&mut self, id: HarnessRequestId, text: String, tx: &mut Tx) {
        self.step_question(id, StepInput::Text(text), tx);
    }

    fn step_question(&mut self, id: HarnessRequestId, input: StepInput, tx: &mut Tx) {
        if !self.model.connected() || self.model.requests.sending.contains(&id) {
            return;
        }
        let Some(schema) = question_schema(&self.model, id) else {
            return;
        };
        let steps = question_fields(&schema);
        let form = self.model.requests.form_mut(id);
        form.error = None;
        let advance = match &input {
            StepInput::Text(_) => true,
            StepInput::Choice { advance, .. } => *advance,
        };
        if let Some(field) = steps.get(form.step) {
            let name = field.name;
            let selectable = !field.options.is_empty();
            match input {
                StepInput::Choice { value, .. } => {
                    form.fields.insert(name.to_owned(), value);
                }
                StepInput::Text(text) if !selectable => {
                    if text.is_empty() {
                        form.raw_inputs.remove(name);
                    } else {
                        form.raw_inputs.insert(name.to_owned(), text.clone());
                    }
                    form.fields.remove(name);
                    match parse_field_text(field, text) {
                        Ok(Some(value)) => {
                            form.fields.insert(name.to_owned(), value);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            form.error = Some(viz_client::report(&error));
                            self.finish_mutation(Some(tx), true);
                            return;
                        }
                    }
                }
                StepInput::Text(_) => {}
            }
            if advance && let Err(error) = validate_answer(field, form.fields.get(name)) {
                form.error = Some(viz_client::report(&error));
                self.finish_mutation(Some(tx), true);
                return;
            }
        }
        if !advance {
            self.finish_mutation(Some(tx), true);
            return;
        }
        if form.step + 1 < steps.len() {
            form.step += 1;
            self.finish_mutation(Some(tx), true);
            return;
        }
        let fields = form.fields.clone();
        self.answer_request(id, RequestAnswer::Accept { fields }, Some(tx));
    }

    pub(crate) fn reconcile_requests(&mut self) {
        let environment = self.model.active_env_key();
        if self.model.requests.environment != environment {
            self.model.requests = crate::state::requests::Requests {
                environment: environment.to_owned(),
                ..Default::default()
            };
        }
        if !self.model.connected() {
            self.model.requests.sending.clear();
        }
    }
}

fn question_schema(model: &crate::state::Model, id: HarnessRequestId) -> Option<serde_json::Value> {
    let request = pending(model).find(|request| request.id == id)?;
    let RequestBody::Question { schema, .. } = request.body.inline()?;
    Some(schema.clone())
}
