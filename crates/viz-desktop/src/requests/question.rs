//! Composer-attached editor for an ACP elicitation form.

use rune::{El, KeyEvent, ScrollSpec, TextEdit, Tx, col, icon, row, text};
use rune_kit::{ButtonVariant, IconButtonVariant, Markdown};
use viz_client::protocol::{
    FieldKind, FormValue, HarnessRequestId, QuestionField, RequestAnswer, RequestBody,
    RequestBodyView, ThreadId, question_fields,
};

use super::{Digits, choice_button, on_digit};
use crate::{
    app::Desktop,
    state::requests::{pending, question},
    theme::{ICON_SMALL, S4, S8, S12, Size, Theme},
    ui,
};

pub fn sync(app: &mut Desktop) {
    let current = question(&app.model).map(|request| {
        let step = app
            .model
            .requests
            .forms
            .get(&request.id)
            .map_or(0, |form| form.step);
        (request.id, step)
    });
    if app.widgets.request_step == current {
        return;
    }
    app.widgets.request_step = current;
    let value = current.and_then(|(id, step)| {
        let request = question(&app.model)?;
        let RequestBody::Question { schema, .. } = request.body.inline()?;
        let name = question_fields(schema).get(step)?.name;
        let form = app.model.requests.forms.get(&id)?;
        if let Some(raw) = form.raw_inputs.get(name) {
            return Some(raw.clone());
        }
        let value = form.fields.get(name)?;
        match value {
            FormValue::Text(text) => Some(text.clone()),
            FormValue::Number(number) => Some(number.to_string()),
            _ => None,
        }
    });
    app.widgets.request_edit = TextEdit::new(value.as_deref().unwrap_or_default());
}

fn select(app: &mut Desktop, id: HarnessRequestId, kind: FieldKind, value: &str, tx: &mut Tx) {
    if kind == FieldKind::Choices {
        let mut values = question(&app.model)
            .and_then(|request| {
                let RequestBody::Question { schema, .. } = request.body.inline()?;
                let form = app.model.requests.forms.get(&id)?;
                let name = question_fields(schema).get(form.step)?.name;
                match form.fields.get(name)? {
                    FormValue::Choices(values) => Some(values.clone()),
                    _ => None,
                }
            })
            .unwrap_or_default();
        if let Some(index) = values.iter().position(|entry| entry == value) {
            values.remove(index);
        } else {
            values.push(value.to_owned());
        }
        app.request_choose(id, FormValue::Choices(values), false, tx);
    } else {
        let selection = if kind == FieldKind::Boolean {
            FormValue::Boolean(value == "true")
        } else {
            FormValue::Text(value.to_owned())
        };
        app.request_choose(id, selection, true, tx);
    }
}

pub fn on_draft_key(app: &mut Desktop, event: &KeyEvent, tx: &mut Tx) -> bool {
    if app.widgets.draft.preedit().is_some()
        || !app.widgets.draft.text.is_empty()
        || !app.model.connected()
    {
        return false;
    }
    if let Some(request) = question(&app.model)
        && let Some(RequestBody::Question { schema, .. }) = request.body.inline()
    {
        let form = app.model.requests.forms.get(&request.id);
        if !form.is_some_and(|form| form.collapsed)
            && !app.model.requests.sending.contains(&request.id)
        {
            let id = request.id;
            let fields = question_fields(schema);
            let Some(field) = fields.get(form.map_or(0, |form| form.step)) else {
                return false;
            };
            let kind = field.kind;
            let chosen = super::digit(event, tx, Digits::Alt)
                .and_then(|digit| field.options.get(digit - 1))
                .map(|option| option.value.to_owned());
            if let Some(value) = chosen {
                if !tx.key_repeat() {
                    select(app, id, kind, &value, tx);
                }
                return true;
            }
            return false;
        }
    }
    false
}

fn prose(source: &str, t: &Theme) -> El {
    Markdown::new(source.to_owned())
        .style(t.markdown())
        .selectable(true)
        .build(&t.kit)
}

fn action(
    label: &str,
    variant: ButtonVariant,
    disabled: bool,
    t: &Theme,
    handler: impl Fn(&mut Desktop, &mut Tx) + 'static,
) -> El {
    rune_kit::Button::new(label)
        .variant(variant)
        .control_size(Size::Compact.kit())
        .disabled(disabled)
        .on_press_tx(handler)
        .build(&t.kit)
}

fn editor(
    app: &Desktop,
    id: HarnessRequestId,
    field: &QuestionField<'_>,
    disabled: bool,
    t: &Theme,
) -> El {
    let options = &field.options;
    let label = field.title;
    if field.kind == FieldKind::Unsupported {
        return col()
            .w_full()
            .gap(S4)
            .child(text(label).font(t.small_medium).color(t.text_strong))
            .child(
                text("This field type isn’t supported in the inline form. Use Decline to skip.")
                    .font(t.small)
                    .color(t.muted)
                    .wrap(),
            );
    }
    if options.is_empty() {
        let input = rune_kit::TextInput::new(&app.widgets.request_edit)
            .label(label)
            .placeholder("Enter an answer")
            .width(None)
            .disabled(disabled)
            .on_edit(|app: &mut Desktop| &mut app.widgets.request_edit)
            .on_change(move |app: &mut Desktop, tx| {
                let value = app.widgets.request_edit.text.clone();
                app.request_typed(id, value, tx);
            })
            .on_submit(move |app: &mut Desktop, tx| {
                let value = app.widgets.request_edit.text.clone();
                app.request_next(id, value, tx);
            })
            .build(&t.kit);
        return rune_kit::Field::new()
            .label(label)
            .control(input)
            .build(&t.kit);
    }
    let selected = app
        .model
        .requests
        .forms
        .get(&id)
        .and_then(|form| form.fields.get(field.name));
    let kind = field.kind;
    let keyboard: Vec<_> = options
        .iter()
        .map(|option| option.value.to_owned())
        .collect();
    col()
        .gap(S4)
        .child(text(label).font(t.small).color(t.text))
        .children(options.iter().copied().enumerate().map(|(index, option)| {
            let active = match selected {
                Some(FormValue::Choices(values)) => {
                    values.iter().any(|entry| entry == option.value)
                }
                Some(FormValue::Text(text)) => text == option.value,
                Some(FormValue::Boolean(flag)) => option.value == flag.to_string(),
                _ => false,
            };
            let value = option.value.to_owned();
            row()
                .key(format!("question-choice-{index}"))
                .center_y()
                .gap(S8)
                .child(
                    choice_button(option.label, index, disabled, Digits::Alt)
                        .variant(ButtonVariant::Ghost)
                        .control_size(Size::Small.kit())
                        .state(if disabled {
                            rune_kit::State::Disabled
                        } else if active {
                            rune_kit::State::Pressed
                        } else {
                            rune_kit::State::Rest
                        })
                        .on_press_tx(move |app: &mut Desktop, tx| {
                            select(app, id, kind, &value, tx);
                        })
                        .build(&t.kit)
                        .checked(active),
                )
                .children(
                    option
                        .description
                        .map(|hint| text(hint).font(t.small).color(t.muted).grow(1.0)),
                )
        }))
        .on_key(move |app: &mut Desktop, event, tx| {
            !disabled
                && on_digit(
                    app,
                    event,
                    tx,
                    Digits::Bare,
                    keyboard.iter(),
                    |app, value, tx| select(app, id, kind, value, tx),
                )
        })
}

pub fn drawer(app: &Desktop, t: &Theme) -> Option<El> {
    let request = pending(&app.model).next()?;
    if let RequestBodyView::Deferred { message_preview } = &request.body {
        return Some(deferred(
            app,
            request.id,
            request.thread,
            message_preview,
            t,
        ));
    }
    let RequestBody::Question { message, schema } = request
        .body
        .inline()
        .expect("a pending request is inline here");
    let id = request.id;
    let form = app.model.requests.forms.get(&id);
    let step = form.map_or(0, |form| form.step);
    let collapsed = form.is_some_and(|form| form.collapsed);
    let sending = app.model.requests.sending.contains(&id);
    let disabled = sending || !app.model.connected();
    let fields = question_fields(schema);
    let last = step + 1 >= fields.len();
    let header = row()
        .key("question-header")
        .gap(S8)
        .px(S12)
        .center_y()
        .child(icon(&ui::INFO, ICON_SMALL).color(t.accent))
        .child(
            text(if sending {
                "Sending answer…"
            } else {
                "Question from agent"
            })
            .font(t.small)
            .color(t.text),
        )
        .children((fields.len() > 1).then(|| {
            text(format!("{}/{}", step + 1, fields.len()))
                .font(t.small)
                .color(t.muted)
        }))
        .child(rune::el().grow(1.0))
        .child(
            rune_kit::IconButton::new(if collapsed {
                &ui::CHEVRON_OPEN
            } else {
                &ui::CHEVRON_UP
            })
            .help(if collapsed {
                "Expand question"
            } else {
                "Collapse question"
            })
            .variant(IconButtonVariant::Ghost)
            .control_size(Size::Compact.kit())
            .on_press_tx(move |app: &mut Desktop, tx| app.toggle_request_collapse(id, tx))
            .build(&t.kit),
        );
    let mut content = col().gap(S8).w_full().padding(S12).child(prose(message, t));
    if let Some(field) = fields.get(step) {
        content = content
            .children(field.description.map(|description| prose(description, t)))
            .child(editor(app, id, field, disabled, t));
    }
    let error = form.and_then(|form| form.error.as_deref());
    content = content.children(error.map(|message| text(message).font(t.small).color(t.danger)));
    let controls = controls(id, step, last, disabled, t);
    Some(
        ui::tucked_drawer(
            format!("question-{id}"),
            10,
            col().child(header).children((!collapsed).then(|| {
                col()
                    .child(ui::rule(t))
                    .child(
                        col()
                            .key(format!("question-body-{step}"))
                            .max_h(280.0)
                            .scroll(ScrollSpec {
                                stick_bottom: false,
                            })
                            .scroll_anchor()
                            .child(content),
                    )
                    .child(controls)
            })),
            t,
        )
        .transition(crate::motion::tucked_deck()),
    )
}

fn deferred(app: &Desktop, id: HarnessRequestId, thread: ThreadId, message: &str, t: &Theme) -> El {
    let loading = app.model.requests.loading.contains(&id);
    let status = if loading {
        row()
            .gap(S8)
            .center_y()
            .child(ui::spinner(t))
            .child(text("Loading question…").font(t.small).color(t.muted))
    } else {
        row()
            .gap(S8)
            .center_y()
            .child(action(
                "Retry",
                ButtonVariant::Ghost,
                !app.model.connected(),
                t,
                move |app, _tx| app.load_request_bodies(thread),
            ))
            .child(
                text("The full question could not be loaded.")
                    .font(t.small)
                    .color(t.muted),
            )
    };
    let content = col()
        .key("deferred-question")
        .gap(S8)
        .w_full()
        .padding(S12)
        .child(
            row()
                .gap(S8)
                .center_y()
                .child(icon(&ui::INFO, ICON_SMALL).color(t.accent))
                .child(text("Question from agent").font(t.small).color(t.text)),
        )
        .child(prose(message, t))
        .child(status);
    ui::tucked_drawer(format!("question-{id}"), 10, content, t)
        .transition(crate::motion::tucked_deck())
}

fn controls(id: HarnessRequestId, step: usize, last: bool, disabled: bool, t: &Theme) -> El {
    row()
        .key("question-actions")
        .gap(S4)
        .px(S12)
        .pb(S8)
        .child(action(
            "Decline",
            ButtonVariant::Ghost,
            disabled,
            t,
            move |app, tx| {
                app.answer_request(id, RequestAnswer::Decline, Some(tx));
            },
        ))
        .child(rune::el().grow(1.0))
        // Keyed so Next keeps its identity when Back appears on the second step.
        .children((step > 0).then(|| {
            action("Back", ButtonVariant::Ghost, disabled, t, move |app, tx| {
                let text = app.widgets.request_edit.text.clone();
                app.request_back(id, text, tx);
            })
            .key("back")
        }))
        .child(
            action(
                if last { "Submit" } else { "Next" },
                ButtonVariant::Submit,
                disabled,
                t,
                move |app, tx| {
                    let text = app.widgets.request_edit.text.clone();
                    app.request_next(id, text, tx);
                },
            )
            .key("next"),
        )
}
