//! Unified model picker: one docked popover above the composer that picks the
//! harness, model, reasoning effort, extra ACP options, and speed.
//!
//! Layout is a `44pt` harness rail ([`rail`]), a `316pt` searchable model
//! list ([`models`]), a `192pt` effort-and-options column naming the model it
//! configures ([`options`]), and an optional `44pt` footer for the speed tier.
//! The surface is flat `surface_raised` (borderless in dark mode, `hairline`
//! in light) with no shadow.
//!
//! Keyboard focus never leaves the search field: the model's
//! [`PickerColumn`] decides where arrows, Enter, Tab and type-ahead go, and
//! rows in other columns draw their ring with `focus_ring_for` the field.
//! State and derivations live in [`crate::state::model_menu`] and
//! [`crate::state::model_options`]; transitions live in [`actions`].
//!
//! [`trigger_button`] (composer footer) is the public entry point.

mod actions;
mod models;
mod options;
mod rail;

use actions::{MODEL_FIELD as FIELD, MODEL_LIST, PickerKey};
use rune::{El, Key, KeyEvent, Tx, col, icon, row, text};
use rune_kit_core::{Placement, scrim};

use crate::{
    app::Desktop,
    keymap::Bind,
    state::{Picker, PickerColumn, context_badge, effort_column, picker_list, picker_scope, speed},
    theme::{
        HAIRLINE, ICON_SMALL, MODEL_PICKER_BODY_HEIGHT, MODEL_PICKER_OPTIONS_WIDTH,
        MODEL_PICKER_RAIL_WIDTH, RADIUS_XS, S4, S8, S12, S16, Theme,
    },
    ui,
};

/// Element key of the trigger the popover anchors to.
pub const TRIGGER: &str = "model-trigger";
/// Model list column width.
const MODELS_WIDTH: f32 = 316.0;
/// Footer bar height.
const FOOTER_HEIGHT: f32 = 44.0;
/// Header row height shared by the search field and the options header.
const HEADER_HEIGHT: f32 = 33.0;
/// Widest model name in the trigger.
const TRIGGER_NAME_MAX: f32 = 224.0;

fn close(desktop: &mut Desktop) {
    desktop.model_picker_close(None);
}

/// Whether the model picker is open.
#[must_use]
pub fn is_open(desktop: &Desktop) -> bool {
    desktop.model.composer.open_picker == Some(Picker::Model)
}

/// The composer footer's model trigger: harness mark, model short name,
/// effort suffix, fast bolt and context badge. Mounts the popover into `layer`
/// while open.
#[expect(
    clippy::too_many_lines,
    reason = "the model picker trigger composes its model, effort, and popover state"
)]
pub fn trigger_button(
    desktop: &Desktop,
    window: [f32; 2],
    theme: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    let scope = picker_scope(&desktop.model)?;
    let picker = scope.picker();
    let open = is_open(desktop);
    let name = picker
        .as_ref()
        .and_then(crate::state::ModelPicker::model_label)
        .unwrap_or_else(|| scope.harness_name());
    let label = picker
        .as_ref()
        .map_or_else(|| name.to_owned(), |picker| picker.label().into_owned());
    let mut trigger = ui::picker_trigger(TRIGGER, open, crate::theme::Size::Compact, theme)
        .label("Model")
        .a11y_value(label)
        .shrink()
        .on_press(|desktop: &mut Desktop, tx: &mut Tx| desktop.model_picker_toggle(Some(tx)))
        .child(
            icon(ui::harness_icon(scope.harness), ICON_SMALL + S4)
                .color(theme.text)
                .a11y_hidden(),
        )
        .child(
            text(name)
                .font(theme.ui_medium)
                .color(theme.text_strong)
                .max_w(TRIGGER_NAME_MAX)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(name)
                .a11y_hidden(),
        );
    if let Some((_, level)) = picker
        .as_ref()
        .and_then(crate::state::ModelPicker::level_selection)
    {
        // The level, fast mark, and context badge come and go independently;
        // keys keep each one's identity.
        trigger = trigger.child(
            text(level)
                .key("level")
                .font(theme.ui)
                .color(theme.muted)
                .group_color(theme.text)
                .a11y_hidden(),
        );
    }
    if speed(&scope).is_some_and(|speed| speed.is_fast) {
        trigger = trigger.child(
            icon(&ui::ZAP, ICON_SMALL)
                .key("fast")
                .color(theme.warning)
                .a11y_hidden(),
        );
    }
    if let Some(badge) = context_badge(&scope) {
        trigger = trigger.child(
            text(badge)
                .key("context")
                .font(theme.mono_micro)
                .color(theme.muted)
                .px(S4)
                .radius(RADIUS_XS)
                .fill(theme.chip_fill)
                .a11y_hidden(),
        );
    }
    let trigger = ui::with_tooltip(trigger, "Model", Some(&Bind::ModelPicker.label()));
    if open {
        popover(desktop, window, theme, layer);
    }
    Some(trigger)
}

#[expect(
    clippy::too_many_lines,
    reason = "the model picker popover composes its rail, columns, and footer"
)]
fn popover(desktop: &Desktop, window: [f32; 2], theme: &Theme, layer: &mut Vec<El>) {
    let Some(list) = picker_list(&desktop.model) else {
        return;
    };
    let state = &desktop.model.composer.model_menu;
    let column = effort_column(&list, state, desktop.model.core.catalog());
    let width =
        (MODEL_PICKER_RAIL_WIDTH + MODELS_WIDTH + MODEL_PICKER_OPTIONS_WIDTH).min(window[0] - S16);
    let mut body = row()
        .key("model-picker-body")
        .w_full()
        .h(MODEL_PICKER_BODY_HEIGHT)
        .min_h(0.0);
    if !list.searching {
        body = body
            .child(rail::rail(desktop, &list, theme))
            .child(divider(theme));
    }
    body = body
        .child(models::column(desktop, &list, theme))
        .child(divider(theme))
        .child(options::column(desktop, &column, theme));
    let mut content = col()
        .w_full()
        .role("dialog")
        .label("Model picker")
        .child(body);
    if let Some(speed) = speed(&list.scope) {
        let footer = row()
            .key("model-picker-footer")
            .w_full()
            .h(FOOTER_HEIGHT)
            .px(S12)
            .gap(S8)
            .center_y()
            .child(
                rune_kit_core::SegmentedControl::new(
                    &["Standard", "Fast"],
                    Some(usize::from(speed.is_fast)),
                )
                .fit()
                .label("Speed")
                .on_pick(|desktop: &mut Desktop, index, tx| {
                    desktop.model_picker_set_fast(index == 1, tx);
                })
                .build(&theme.kit),
            );
        content = content.child(ui::rule(theme)).child(footer);
    }
    let frame = ui::popover_frame("model-picker", width, theme)
        .child(content)
        .modal(true, close)
        .focus_return(TRIGGER);
    layer.push(scrim("model-scrim", close));
    layer.push(rune_kit_core::popover::anchored(
        &theme.overlay,
        frame,
        TRIGGER,
        Placement::TopStart,
        S8,
    ));
    if let Some(submenu) = options::submenu(desktop, &column, window, theme) {
        layer.push(submenu);
    }
}

/// Translates a key in the search field into a picker key, leaving text
/// editing keys to the field.
fn on_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let edit = &desktop.widgets.model_query;
    if edit.preedit().is_some() {
        return false;
    }
    let state = &desktop.model.composer.model_menu;
    let typing = state.column == PickerColumn::Models && state.submenu.is_none();
    let searching = !edit.text.is_empty();
    let caret = edit.anchor.min(edit.focus);
    let left_edge = edit.text.is_empty() || (caret == 0 && edit.anchor == edit.focus);
    let right_edge = edit.anchor == edit.focus && edit.focus == edit.text.len();
    let picked = match (&ev.key, ev.mods.ctrl || ev.mods.cmd || ev.mods.alt) {
        (Key::Command(ch), _) if ch.is_ascii_digit() && *ch != '0' => {
            Some(PickerKey::Digit(*ch as u8 - b'0'))
        }
        (_, true) => None,
        (Key::Up, _) => Some(PickerKey::Up),
        (Key::Down, _) => Some(PickerKey::Down),
        (Key::Left, _) if !typing => Some(PickerKey::Left { edge: left_edge }),
        (Key::Left, _) if !ev.mods.shift && left_edge && !searching => {
            Some(PickerKey::Left { edge: true })
        }
        (Key::Right, _) if !typing => Some(PickerKey::Right { edge: right_edge }),
        (Key::Right, _) if !ev.mods.shift && right_edge => Some(PickerKey::Right { edge: true }),
        (Key::Enter, _) if !tx.key_repeat() => Some(PickerKey::Enter),
        (Key::Enter, _) => return true,
        (Key::Tab, _) => Some(PickerKey::Tab {
            back: ev.mods.shift,
        }),
        (Key::Escape, _) => Some(PickerKey::Escape),
        (Key::Text(text), _) if !typing => match text.as_str() {
            " " => Some(PickerKey::Space),
            other => other.chars().next().map(PickerKey::Char),
        },
        (Key::Text(text), _)
            if edit.text.is_empty()
                && desktop.model.composer.model_menu.tab
                    == Some(crate::state::RailTab::Favorites) =>
        {
            text.chars()
                .next()
                .and_then(|ch| ch.to_digit(10))
                .and_then(|digit| u8::try_from(digit).ok())
                .filter(|digit| *digit > 0)
                .map(PickerKey::Digit)
        }
        _ => None,
    };
    let Some(key) = picked else {
        return !typing && matches!(ev.key, Key::Backspace | Key::Delete);
    };
    desktop.model_picker_key(key, tx);
    true
}

/// A `1pt` vertical hairline between columns.
fn divider(theme: &Theme) -> El {
    rune::el()
        .w(HAIRLINE)
        .h_full()
        .fill(theme.hairline)
        .a11y_hidden()
}
