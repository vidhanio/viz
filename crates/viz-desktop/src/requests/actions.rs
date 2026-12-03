//! Direct harness request form and RPC methods on [`Desktop`].

use rune::Tx;
use viz_client::protocol::{
    AnswerRequest, FormParseError, FormValue, HarnessRequestId, RequestAnswer, RequestBody,
    question_fields,
};

use crate::{app::Desktop, model::requests::pending};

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
                    Err(err) if !matches!(err, viz_client::Error::Closed) => {
                        desktop.show_toast(
                            tx,
                            "Couldn’t answer request",
                            Some(err.to_string()),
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
                if text.trim().is_empty() {
                    form.fields.remove(field.name);
                } else if let Ok(value) = field.parse_text(text) {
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
        self.step_question(id, None, Some(value), advance, tx);
    }

    pub fn request_next(&mut self, id: HarnessRequestId, text: String, tx: &mut Tx) {
        self.step_question(id, Some(text), None, true, tx);
    }

    fn step_question(
        &mut self,
        id: HarnessRequestId,
        text: Option<String>,
        choice: Option<FormValue>,
        advance: bool,
        tx: &mut Tx,
    ) {
        if !self.model.connected() || self.model.requests.sending.contains(&id) {
            return;
        }
        let Some(schema) = question_schema(&self.model, id) else {
            return;
        };
        let steps = question_fields(&schema);
        let form = self.model.requests.form_mut(id);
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
                            self.finish_mutation(Some(tx), true);
                            return;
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
            self.model.requests = crate::model::requests::Requests {
                environment: environment.to_owned(),
                ..Default::default()
            };
        }
        if !self.model.connected() {
            self.model.requests.sending.clear();
        }
    }
}

fn question_schema(model: &crate::model::Model, id: HarnessRequestId) -> Option<serde_json::Value> {
    pending(model)
        .find(|request| request.id == id)
        .map(|request| {
            let RequestBody::Question { schema, .. } = &request.body;
            schema.clone()
        })
}
