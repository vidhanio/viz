//! The picker's `192pt` options column and its side submenu.
//!
//! The `33pt` header reads "Reasoning" (or "Options") and names the model the
//! column configures: always the previewed model, never a stale one.
//! Below sit `32pt` effort radio rows, then a hairline and
//! the harness's extra ACP options: switches toggle in place, selects open a
//! non-modal side submenu that `ArrowLeft`/`Escape` close on their own.

use rune::{Align, Color, El, Side, col, icon, row, text};

use super::{FIELD, HEADER_HEIGHT};
use crate::{
    app::Desktop,
    state::{EffortColumn, EffortLevel, ExtraOption, PickerColumn, sentence_label},
    theme::{
        HAIRLINE, ICON_SMALL, MODEL_PICKER_OPTIONS_WIDTH, RADIUS_XS, S2, S4, S6, S8, S10, S12, S16,
        S32, S40, Theme,
    },
    ui,
};

/// Side submenu width.
const SUBMENU_WIDTH: f32 = 240.0;

fn option_key(id: &str) -> String {
    format!("model-option-{id}")
}

/// The options column for `column`'s model.
#[expect(
    clippy::too_many_lines,
    reason = "the options column composes its levels, extras, and highlights"
)]
pub(super) fn column(desktop: &Desktop, column: &EffortColumn<'_>, theme: &Theme) -> El {
    let state = &desktop.model.composer.model_menu;
    let keyboard = state.column == PickerColumn::Options && state.submenu.is_none();
    let cursor = keyboard.then_some(state.option_cursor);
    let title = if column.levels.is_empty() && !column.extras.is_empty() {
        "Options"
    } else {
        "Reasoning"
    };
    let header = row()
        .key("model-options-header")
        .w_full()
        .h(HEADER_HEIGHT - HAIRLINE)
        .px(S12)
        .gap(S8)
        .center_y()
        .child(text(title).font(theme.small_medium).color(theme.muted))
        .child(rune::spacer())
        .children(column.model_label.map(|name| {
            text(name)
                .key("model-options-model")
                .font(theme.micro)
                .color(theme.faint)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(name)
        }));
    let mut body = col()
        .key("model-options")
        .role("radiogroup")
        .label(title)
        .w_full()
        .px(S8)
        .pt(S10)
        .pb(S6)
        .gap(S2)
        .instant_changes();
    if column.loading {
        body = body.child(
            row()
                .key("levels-loading")
                .h(S32)
                .px(S8)
                .gap(S6)
                .center_y()
                .child(ui::spinner(theme))
                .child(text("Loading levels…").font(theme.small).color(theme.faint)),
        );
    } else if column.levels.is_empty() {
        body = body.child(
            text("No effort levels")
                .key("levels-empty")
                .font(theme.small)
                .color(theme.faint)
                .px(S4)
                .py(S16),
        );
    }
    for level in column.levels.iter().filter(|_| !column.loading) {
        body = body.child(level_row(column, level, cursor == Some(level.index), theme));
    }
    if !column.extras.is_empty() {
        body = body.child(ui::rule(theme).mt(S4).mb(S4));
    }
    let offset = column.levels.len();
    for (index, extra) in column.extras.iter().enumerate() {
        let open = state.submenu.as_deref() == Some(extra.option().id.as_str());
        body = body.child(extra_row(
            *extra,
            cursor == Some(offset + index) || open,
            column.editable,
            theme,
        ));
    }
    col()
        .key("model-options-column")
        .w(MODEL_PICKER_OPTIONS_WIDTH)
        .shrink()
        .h_full()
        .child(header)
        .child(ui::rule(theme))
        .child(ui::scroll_viewport(
            "model-options-scroll",
            ui::ScrollMode::Top,
            body,
            theme,
        ))
}

fn base_row(key: String, label: &str, highlighted: bool, theme: &Theme) -> El {
    let mut item = row()
        .key(key)
        .label(label)
        .focusable(false)
        .preserve_focus_on_press(true)
        .w_full()
        .px(S8)
        .gap(S8)
        .center_y()
        .radius(RADIUS_XS)
        .fill(if highlighted {
            theme.selected
        } else {
            Color::TRANSPARENT
        })
        .hover_group();
    if highlighted {
        item = item.focus_ring_for(FIELD, HAIRLINE, -HAIRLINE, theme.accent);
    } else {
        item = item.hover(theme.hover_wash);
    }
    item
}

fn level_row(
    column: &EffortColumn<'_>,
    level: &EffortLevel<'_>,
    highlighted: bool,
    theme: &Theme,
) -> El {
    let mut item = base_row(
        format!("level-{}", level.value),
        &level.label,
        highlighted,
        theme,
    )
    .role("radio")
    .checked(level.checked)
    .h(S32)
    .child(
        text(level.label.as_ref())
            .font(if level.checked {
                theme.ui_medium
            } else {
                theme.ui
            })
            .color(if level.checked {
                theme.text_strong
            } else {
                theme.text
            })
            .min_w(0.0)
            .shrink()
            .truncate()
            .a11y_hidden(),
    )
    .child(rune::spacer());
    if level.checked {
        item = item.child(
            icon(&ui::CHECK, ICON_SMALL)
                .key("check")
                .color(theme.text_strong)
                .a11y_hidden(),
        );
    } else if level.default {
        item = item.child(
            text("Default")
                .key("default")
                .font(theme.micro)
                .color(theme.faint)
                .a11y_hidden(),
        );
    }
    match (&column.model, column.option_id) {
        (Some(model), Some(option)) if column.editable => {
            let model = model.clone();
            let option = option.to_owned();
            let value = level.value.to_owned();
            item.on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
                desktop.model_picker_choose_level(&model, option.clone(), value.clone(), tx);
            })
        }
        _ => item.disabled(true),
    }
}

fn stack(label: &str, value: &str, theme: &Theme) -> El {
    col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(S2)
        .a11y_hidden()
        .child(
            text(sentence_label(label))
                .font(theme.small)
                .color(theme.muted)
                .truncate()
                .help_when_truncated(label),
        )
        .child(
            text(value)
                .font(theme.ui)
                .color(theme.text)
                .truncate()
                .help_when_truncated(value),
        )
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "highlight and editability are independent row states, not one mode"
)]
fn extra_row(extra: ExtraOption<'_>, highlighted: bool, editable: bool, theme: &Theme) -> El {
    let option = extra.option();
    let item = base_row(option_key(&option.id), &option.name, highlighted, theme)
        .min_h(S40)
        .py(S6)
        .disabled(!editable);
    match extra {
        ExtraOption::Toggle { on, .. } => {
            let opt_id = option.id.clone();
            let toggle = move |desktop: &mut Desktop, tx: &mut rune::Tx| {
                desktop.model_picker_set_option(
                    opt_id.clone(),
                    viz_client::protocol::OptionValue::Boolean(!on),
                    tx,
                );
            };
            item.role("switch")
                .checked(on)
                .on_press(toggle.clone())
                .child(stack(&option.name, if on { "On" } else { "Off" }, theme))
                .child(
                    rune_kit_core::Switch::new(on)
                        .disabled(!editable)
                        .on_toggle_tx(toggle)
                        .build(&theme.kit)
                        .a11y_hidden(),
                )
        }
        ExtraOption::Select { value, .. } => {
            let opt_id = option.id.clone();
            item.role("button")
                .a11y_value(value.map_or("", |choice| choice.name.as_str()))
                .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
                    desktop.model_picker_open_submenu(opt_id.clone(), tx);
                })
                .child(stack(
                    &option.name,
                    value.map_or("Choose…", |choice| choice.name.as_str()),
                    theme,
                ))
                .child(
                    icon(&ui::CHEVRON, ICON_SMALL)
                        .color(theme.faint)
                        .group_color(theme.text)
                        .a11y_hidden(),
                )
        }
    }
}

/// The open select option's side submenu, anchored right of its row.
pub(super) fn submenu(
    desktop: &Desktop,
    column: &EffortColumn<'_>,
    window: [f32; 2],
    theme: &Theme,
) -> Option<El> {
    let state = &desktop.model.composer.model_menu;
    let open = state.submenu.as_deref()?;
    let (option, value) = column.extras.iter().find_map(|extra| match *extra {
        ExtraOption::Select { option, value } if option.id == open => Some((option, value)),
        ExtraOption::Select { .. } | ExtraOption::Toggle { .. } => None,
    })?;
    let mut items = col()
        .key("model-submenu-items")
        .role("listbox")
        .label(&option.name)
        .w_full()
        .padding(ui::MENU_INSET)
        .gap(S2)
        .instant_changes();
    for (index, choice) in option.choices().iter().enumerate() {
        let checked = value == Some(choice);
        let id = option.id.clone();
        let picked = choice.value.clone();
        let mut entry = ui::list_row(format!("model-submenu-{}", choice.value), &choice.name)
            .selected(checked)
            .highlighted(state.submenu_cursor == index)
            .focus_ring_for(FIELD)
            .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
                desktop.model_picker_set_option(
                    id.clone(),
                    viz_client::protocol::OptionValue::Select(picked.clone()),
                    tx,
                );
                desktop.model_picker_close_submenu(tx);
            });
        if let Some(description) = &choice.description {
            entry = entry.subtitle(description);
        }
        items = items.child(entry.build(theme).preserve_focus_on_press(true));
    }
    Some(
        ui::nested_popover_frame("model-submenu", SUBMENU_WIDTH, theme)
            .min_w(0.0)
            .min_h(0.0)
            .max_w((window[0] - S16).max(0.0))
            .max_h((window[1] - S16).max(0.0))
            .child(rune_kit_core::popover::fit_scroll(items))
            .anchored_fit(option_key(&option.id), Side::Right, Align::Start, S4)
            .instant_changes()
            .motion_intent(rune::MotionIntent::CUT)
            .paint_order(41),
    )
}
