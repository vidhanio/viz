//! Composer-attached editor for an ACP elicitation form.

use rune::{El, KeyEvent, ScrollSpec, TextEdit, Tx, col, icon, row, text};
use rune_kit_core::{ButtonVariant, IconButtonVariant, Markdown};
use viz_client::{
    action::Action,
    protocol::{
        FieldKind, FormValue, HarnessRequestId, QuestionField, RequestAnswer, RequestBody,
        RequestBodyView,
    },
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
        let RequestBody::Question { fields, .. } = request.body.inline()? else {
            return None;
        };
        let name = fields.get(step)?.name.as_str();
        let form = app.model.requests.forms.get(&id)?;
        if let Some(raw) = form.raw_inputs.get(name) {
            return Some(raw.clone());
        }
        let value = form.fields.get(name)?;
        match value {
            FormValue::Text(text) => Some(text.clone()),
            FormValue::Number(number) => Some(number.to_string()),
            FormValue::Boolean(_) | FormValue::Choices(_) => None,
        }
    });
    app.widgets.request_edit = TextEdit::new(value.as_deref().unwrap_or_default());
}

fn select(app: &mut Desktop, id: HarnessRequestId, kind: FieldKind, value: &str, tx: &mut Tx) {
    if kind == FieldKind::Choices {
        let mut values = question(&app.model)
            .and_then(|request| {
                let RequestBody::Question { fields, .. } = request.body.inline()? else {
                    return None;
                };
                let form = app.model.requests.forms.get(&id)?;
                let name = fields.get(form.step)?.name.as_str();
                match form.fields.get(name)? {
                    FormValue::Choices(values) => Some(values.clone()),
                    FormValue::Boolean(_) | FormValue::Number(_) | FormValue::Text(_) => None,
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
        && let Some(RequestBody::Question { fields, .. }) = request.body.inline()
    {
        let form = app.model.requests.forms.get(&request.id);
        if !form.is_some_and(|form| form.collapsed)
            && !app.model.core.questions().sending(request.id)
        {
            let id = request.id;
            let Some(field) = fields.get(form.map_or(0, |form| form.step)) else {
                return false;
            };
            let kind = field.kind;
            let chosen = super::digit(event, tx, Digits::Alt)
                .and_then(|digit| field.options.get(digit - 1))
                .map(|option| option.value.clone());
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

fn prose(source: &str, theme: &Theme) -> El {
    Markdown::new(source.to_owned())
        .style(theme.markdown())
        .selectable(true)
        .build(&theme.kit)
}

fn action(
    label: &str,
    variant: ButtonVariant,
    disabled: bool,
    theme: &Theme,
    handler: impl Fn(&mut Desktop, &mut Tx) + 'static,
) -> El {
    rune_kit_core::Button::new(label)
        .variant(variant)
        .control_size(Size::Compact.kit())
        .disabled(disabled)
        .on_press(handler)
        .build(&theme.kit)
}

#[expect(
    clippy::too_many_lines,
    reason = "one question editor composes its fields, step controls, and validation"
)]
fn editor(
    app: &Desktop,
    id: HarnessRequestId,
    field: &QuestionField,
    disabled: bool,
    theme: &Theme,
) -> El {
    let options = &field.options;
    let label = field.title.as_str();
    if field.kind == FieldKind::Unsupported {
        return col()
            .w_full()
            .gap(S4)
            .child(
                text(label)
                    .font(theme.small_medium)
                    .color(theme.text_strong),
            )
            .child(
                text("This field type isn’t supported in the inline form. Use Decline to skip.")
                    .font(theme.small)
                    .color(theme.muted)
                    .wrap(),
            );
    }
    if options.is_empty() {
        let input = rune_kit_core::TextInput::new(&app.widgets.request_edit)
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
            .build(&theme.kit);
        return rune_kit_core::Field::new()
            .label(label)
            .control(input)
            .build(&theme.kit);
    }
    let selected = app
        .model
        .requests
        .forms
        .get(&id)
        .and_then(|form| form.fields.get(&field.name));
    let kind = field.kind;
    let keyboard: Vec<_> = options.iter().map(|option| option.value.clone()).collect();
    col()
        .gap(S4)
        .child(text(label).font(theme.small).color(theme.text))
        .children(options.iter().enumerate().map(|(index, option)| {
            let active = match selected {
                Some(FormValue::Choices(values)) => values.contains(&option.value),
                Some(FormValue::Text(text)) => *text == option.value,
                Some(FormValue::Boolean(flag)) => option.value == flag.to_string(),
                _ => false,
            };
            let value = option.value.clone();
            row()
                .key(format!("question-choice-{index}"))
                .center_y()
                .gap(S8)
                .child(
                    choice_button(&option.label, index, disabled, Digits::Alt)
                        .variant(ButtonVariant::Ghost)
                        .control_size(Size::Small.kit())
                        .state(if disabled {
                            rune_kit_core::State::Disabled
                        } else if active {
                            rune_kit_core::State::Pressed
                        } else {
                            rune_kit_core::State::Rest
                        })
                        .on_press(move |app: &mut Desktop, tx: &mut Tx| {
                            select(app, id, kind, &value, tx);
                        })
                        .build(&theme.kit)
                        .checked(active),
                )
                .children(
                    option
                        .description
                        .as_deref()
                        .map(|hint| text(hint).font(theme.small).color(theme.muted).grow(1.0)),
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

#[expect(
    clippy::too_many_lines,
    reason = "the request drawer composes its card, actions, and backdrop as one surface"
)]
pub fn drawer(app: &Desktop, theme: &Theme) -> Option<El> {
    let request = pending(&app.model).next()?;
    if let RequestBodyView::Deferred { message_preview } = &request.body {
        return Some(deferred(app, request.id, message_preview, theme));
    }
    let body = request.body.inline()?;
    if let RequestBody::Url { message, url, .. } = body {
        return Some(url_drawer(app, request.id, message, url, theme));
    }
    let RequestBody::Question { message, fields } = body else {
        return None;
    };
    let id = request.id;
    let form = app.model.requests.forms.get(&id);
    let step = form.map_or(0, |form| form.step);
    let collapsed = form.is_some_and(|form| form.collapsed);
    let sending = app.model.core.questions().sending(id);
    let disabled = sending || !app.model.connected();
    let header = row()
        .key("question-header")
        .gap(S8)
        .px(S12)
        .center_y()
        .child(icon(&ui::INFO, ICON_SMALL).color(theme.accent))
        .child(
            text(if sending {
                "Sending answer…"
            } else {
                "Question from agent"
            })
            .font(theme.small)
            .color(theme.text),
        )
        .children((fields.len() > 1).then(|| {
            text(format!("{}/{}", step + 1, fields.len()))
                .font(theme.small)
                .color(theme.muted)
        }))
        .child(rune::el().grow(1.0))
        .child(
            rune_kit_core::IconButton::new(if collapsed {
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
            .on_press(move |app: &mut Desktop, tx: &mut Tx| app.toggle_request_collapse(id, tx))
            .build(&theme.kit),
        );
    let mut content = col()
        .gap(S8)
        .w_full()
        .padding(S12)
        .child(prose(message, theme));
    if let Some(field) = fields.get(step) {
        content = content
            .children(
                field
                    .description
                    .as_deref()
                    .map(|description| prose(description, theme)),
            )
            .child(editor(app, id, field, disabled, theme));
    }
    let error = form.and_then(|form| form.error.as_deref());
    content =
        content.children(error.map(|message| text(message).font(theme.small).color(theme.danger)));
    let controls = controls(id, step, fields.len(), disabled, theme);
    Some(
        ui::tucked_drawer(
            format!("question-{id}"),
            10,
            col().child(header).children((!collapsed).then(|| {
                col()
                    .child(ui::rule(theme))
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
            theme,
        )
        .transition(crate::motion::tucked_deck()),
    )
}

fn url_drawer(app: &Desktop, id: HarnessRequestId, message: &str, url: &str, theme: &Theme) -> El {
    let collapsed = app
        .model
        .requests
        .forms
        .get(&id)
        .is_some_and(|form| form.collapsed);
    let sending = app.model.core.questions().sending(id);
    let disabled = sending || !app.model.connected();
    let header_title = if sending {
        "Sending confirmation…"
    } else {
        "Action required in browser"
    };
    let header = url_header(id, header_title, collapsed, theme);
    let content = url_body(id, message, url, theme);
    let controls = url_controls(id, disabled, theme);
    ui::tucked_drawer(
        format!("question-{id}"),
        10,
        col().child(header).children(
            (!collapsed).then(|| col().child(ui::rule(theme)).child(content).child(controls)),
        ),
        theme,
    )
    .transition(crate::motion::tucked_deck())
}

fn url_header(id: HarnessRequestId, title: &str, collapsed: bool, theme: &Theme) -> El {
    row()
        .key("url-request-header")
        .gap(S8)
        .px(S12)
        .center_y()
        .child(icon(&ui::INFO, ICON_SMALL).color(theme.accent))
        .child(text(title).font(theme.small).color(theme.text))
        .child(rune::el().grow(1.0))
        .child(
            rune_kit_core::IconButton::new(if collapsed {
                &ui::CHEVRON_OPEN
            } else {
                &ui::CHEVRON_UP
            })
            .help(if collapsed {
                "Expand request"
            } else {
                "Collapse request"
            })
            .variant(IconButtonVariant::Ghost)
            .control_size(Size::Compact.kit())
            .on_press(move |app: &mut Desktop, tx: &mut Tx| app.toggle_request_collapse(id, tx))
            .build(&theme.kit),
        )
}

fn url_body(id: HarnessRequestId, message: &str, url: &str, theme: &Theme) -> El {
    let open_url = url.to_owned();
    let copy_url = url.to_owned();
    col()
        .gap(S8)
        .w_full()
        .padding(S12)
        .child(prose(message, theme))
        .child(
            row()
                .gap(S8)
                .center_y()
                .child(
                    text(url.to_owned())
                        .font(theme.mono_small)
                        .color(theme.accent)
                        .truncate()
                        .shrink()
                        .min_w(0.0)
                        .grow(1.0),
                )
                .child(action(
                    "Open URL",
                    ButtonVariant::Ghost,
                    false,
                    theme,
                    move |app, tx| app.timeline_open_url(&open_url, tx),
                ))
                .child(action(
                    "Copy",
                    ButtonVariant::Ghost,
                    false,
                    theme,
                    move |app, tx| {
                        app.timeline_copy_with_feedback(
                            format!("url-request-{id}"),
                            copy_url.clone(),
                            tx,
                        );
                    },
                )),
        )
}

fn url_controls(id: HarnessRequestId, disabled: bool, theme: &Theme) -> El {
    row()
        .key("url-request-actions")
        .gap(S4)
        .px(S12)
        .pb(S8)
        .child(action(
            "Decline",
            ButtonVariant::Ghost,
            disabled,
            theme,
            move |app, tx| app.thread_action(Action::Answer(id, RequestAnswer::Decline), tx),
        ))
        .child(rune::el().grow(1.0))
        .child(action(
            "Confirm",
            ButtonVariant::Submit,
            disabled,
            theme,
            move |app, tx| {
                app.thread_action(
                    Action::Answer(
                        id,
                        RequestAnswer::Accept {
                            fields: std::collections::BTreeMap::new(),
                        },
                    ),
                    tx,
                );
            },
        ))
}

fn deferred(app: &Desktop, id: HarnessRequestId, message: &str, theme: &Theme) -> El {
    let loading = app.model.core.questions().loading();
    let status = if loading {
        row().gap(S8).center_y().child(ui::spinner(theme)).child(
            text("Loading question…")
                .font(theme.small)
                .color(theme.muted),
        )
    } else {
        row()
            .gap(S8)
            .center_y()
            .child(action(
                "Retry",
                ButtonVariant::Ghost,
                !app.model.connected(),
                theme,
                move |app, tx| {
                    app.thread_action(Action::Retry, tx);
                },
            ))
            .child(
                text("The full question could not be loaded.")
                    .font(theme.small)
                    .color(theme.muted),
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
                .child(icon(&ui::INFO, ICON_SMALL).color(theme.accent))
                .child(
                    text("Question from agent")
                        .font(theme.small)
                        .color(theme.text),
                ),
        )
        .child(prose(message, theme))
        .child(status);
    ui::tucked_drawer(format!("question-{id}"), 10, content, theme)
        .transition(crate::motion::tucked_deck())
}

fn controls(
    id: HarnessRequestId,
    step: usize,
    total_steps: usize,
    disabled: bool,
    theme: &Theme,
) -> El {
    let last = step + 1 >= total_steps;
    row()
        .key("question-actions")
        .gap(S4)
        .px(S12)
        .pb(S8)
        .child(action(
            "Decline",
            ButtonVariant::Ghost,
            disabled,
            theme,
            move |app, tx| {
                app.thread_action(Action::Answer(id, RequestAnswer::Decline), tx);
            },
        ))
        .child(rune::el().grow(1.0))
        // Keyed so Next keeps its identity when Back appears on the second step.
        .children((step > 0).then(|| {
            action(
                "Back",
                ButtonVariant::Ghost,
                disabled,
                theme,
                move |app, tx| {
                    let text = app.widgets.request_edit.text.clone();
                    app.request_back(id, text, tx);
                },
            )
            .key("back")
        }))
        .child(
            action(
                if last { "Submit" } else { "Next" },
                ButtonVariant::Submit,
                disabled,
                theme,
                move |app, tx| {
                    let text = app.widgets.request_edit.text.clone();
                    app.request_next(id, text, tx);
                },
            )
            .key("next"),
        )
}
