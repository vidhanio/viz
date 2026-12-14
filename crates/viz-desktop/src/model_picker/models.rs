//! The picker's `316pt` model column: a `33pt` search header aligned with the
//! options header's hairline, then a scrolling list of `32pt` model rows with
//! sub-provider headings, "Show more" folds, favorite stars, `1..9` jump
//! hints, status banners and empty states.

use rune::{Align, El, TextEdit, col, icon, row, text};

use super::{FIELD, HEADER_HEIGHT, MODEL_LIST};
use crate::{
    app::Desktop,
    state::{ListEmpty, ListItem, ModelRow, PickerColumn, PickerList, RailTab},
    theme::{ICON, ICON_SMALL, RADIUS_CONTROL, S4, S6, S8, S20, S24, S28, S32, Theme},
    ui,
};

/// Ring target for rows when the keyboard is in another column: a key no
/// element has, so no ring draws.
const NO_RING: &str = "model-picker-no-ring";

/// The search header and model list.
#[expect(
    clippy::too_many_lines,
    reason = "the model column composes its rows, headers, and search state"
)]
pub(super) fn column(desktop: &Desktop, list: &PickerList<'_>, theme: &Theme) -> El {
    let state = &desktop.model.composer.model_menu;
    let preview = list.preview(state).map(|row| row.model.clone());
    let keyboard = state.column == PickerColumn::Models;
    let search = {
        let input = rune_kit_core::TextInput::new(&desktop.widgets.model_query)
            .placeholder("Search models…")
            .leading_icon(&ui::SEARCH)
            .width(None)
            .plain()
            .label("Search models")
            .active_descendant(preview.as_ref().map(crate::state::ModelRef::row_key))
            .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.model_query)
            .on_change(|desktop: &mut Desktop, tx| {
                let query = desktop.widgets.model_query.text.clone();
                desktop.model_picker_query(query, tx);
            })
            .on_key(super::on_key);
        if desktop.widgets.model_query.text.is_empty() {
            input
        } else {
            input.clear_button().on_action(|desktop: &mut Desktop, tx| {
                desktop.widgets.model_query = TextEdit::new("");
                desktop.widgets.model_query.focused = true;
                desktop.model_picker_query(String::new(), tx);
            })
        }
    }
    .build(&theme.kit)
    .key(FIELD);
    let header = col()
        .w_full()
        .h(HEADER_HEIGHT)
        .child(row().w_full().grow(1.0).px(S4).center_y().child(search))
        .child(ui::rule(theme));
    let mut content = col()
        .key("model-rows")
        .role("listbox")
        .label("Models")
        .w_full()
        .px(S8)
        .py(S6)
        .instant_changes();
    let favorites = !list.searching && list.tab == RailTab::Favorites;
    let mut index = 0;
    for item in &list.items {
        content = content.child(match item {
            ListItem::Header { key, label } => ui::list_header(key, label, theme),
            ListItem::Model(model) => {
                index += 1;
                let highlighted = preview.as_ref() == Some(&model.model);
                let hint = (favorites && index <= 9).then_some(index);
                model_row(
                    model,
                    highlighted,
                    keyboard,
                    hint,
                    list.searching || favorites,
                    theme,
                )
            }
            ListItem::Fold {
                key,
                expanded,
                hidden,
            } => fold(key, *expanded, *hidden, theme),
        });
    }
    if let Some(empty) = list.empty {
        content = content.child(empty_state(empty, &state.query, theme));
    }
    col()
        .key("model-column")
        .grow(1.0)
        .shrink()
        .min_w(240.0)
        .h_full()
        .child(header)
        .child(ui::scroll_viewport(
            MODEL_LIST,
            ui::ScrollMode::Top,
            content,
            theme,
        ))
}

#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one model row composes its name, effort levels, and selection marks"
)]
fn model_row(
    model: &ModelRow<'_>,
    highlighted: bool,
    keyboard: bool,
    hint: Option<usize>,
    mixed: bool,
    theme: &Theme,
) -> El {
    let key = model.model.row_key();
    let mut trailing = row().gap(S6).center_y();
    if model.disabled {
        trailing = trailing.child(rune_kit_core::Badge::new("Unavailable").build(&theme.kit));
    }
    let star = if model.favorite {
        &ui::STAR_FILLED
    } else {
        &ui::STAR
    };
    let rest = if model.favorite || highlighted {
        1.0
    } else {
        0.0
    };
    let fav_model = model.model.clone();
    trailing = trailing.child(
        rune_kit_core::IconButton::new(star)
            .label(if model.favorite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            })
            .variant(rune_kit_core::IconButtonVariant::GhostMuted)
            .control_size(crate::theme::Size::Micro.kit())
            .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
                desktop.model_picker_toggle_favorite(&fav_model, tx);
            })
            .build(&theme.kit)
            .key(format!("{key}-star"))
            .focusable(false)
            .preserve_focus_on_press(true)
            .color(if model.favorite {
                theme.warning
            } else {
                theme.faint
            })
            .group_opacity(rest, 1.0),
    );
    if let Some(hint) = hint {
        trailing =
            trailing.child(rune_kit_core::Keybind::new(&[hint.to_string()]).build(&theme.kit));
    }
    let mut item = ui::list_row(key, model.label)
        .leading(
            icon(ui::harness_icon(&model.model.harness), ICON).color(if mixed {
                theme.text
            } else {
                theme.faint
            }),
        )
        .selected(model.selected)
        .highlighted(highlighted)
        .disabled(model.disabled)
        .focus_ring_for(if keyboard { FIELD } else { NO_RING })
        .trailing(trailing);
    if let Some(tag) = &model.tag {
        item = item.detail(tag.as_ref());
    }
    if !model.disabled {
        let chosen = model.model.clone();
        item = item.on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.model_picker_choose(&chosen, tx);
        });
    }
    let hovered = model.model.clone();
    item.build(theme)
        .preserve_focus_on_press(true)
        .description(model.harness_name)
        .on_hover(move |desktop: &mut Desktop| {
            if desktop.model.composer.model_menu.highlight.as_ref() != Some(&hovered) {
                desktop.model_picker_highlight(hovered.clone());
            }
        })
}

fn fold(key: &str, expanded: bool, hidden: usize, theme: &Theme) -> El {
    let label = if expanded {
        "Show less".to_owned()
    } else {
        format!("Show more ({hidden})")
    };
    let base = row()
        .key(format!("model-fold-{key}"))
        .w_full()
        .h(S28)
        .px(S8)
        .gap(S6)
        .center_y()
        .radius(RADIUS_CONTROL);
    let fold_key = key.to_owned();
    ui::disclosure(base, expanded, theme)
        .label(&label)
        .focusable(false)
        .preserve_focus_on_press(true)
        .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.model_picker_toggle_fold(fold_key.clone(), tx);
        })
        .child(ui::disclosure_chevron(expanded, ICON_SMALL, theme))
        .child(
            text(label)
                .font(theme.small)
                .color(theme.muted)
                .group_color(theme.text)
                .a11y_hidden(),
        )
}

fn empty_state(empty: ListEmpty, query: &str, theme: &Theme) -> El {
    match empty {
        ListEmpty::Loading => ui::skeleton_rows("model-skeleton", 5, S24, theme)
            .px(S8)
            .py(S4),
        ListEmpty::NoFavorites => col()
            .key("model-empty")
            .w_full()
            .py(S32)
            .px(S8)
            .gap(S6)
            .items_center()
            .child(icon(&ui::STAR, S20).color(theme.faint).a11y_hidden())
            .child(
                text("No favorite models yet")
                    .font(theme.ui_medium)
                    .color(theme.text),
            )
            .child(
                text("Star models you use often to pin them here.")
                    .font(theme.small)
                    .color(theme.muted)
                    .wrap()
                    .align(Align::Center),
            ),
        ListEmpty::NoMatches | ListEmpty::NoModels => {
            let message = if empty == ListEmpty::NoMatches {
                format!("No models match \u{201c}{}\u{201d}.", query.trim())
            } else {
                "This harness offers no model choices.".to_owned()
            };
            text(message)
                .key("model-empty")
                .role("status")
                .font(theme.small)
                .color(theme.faint)
                .w_full()
                .py(S32)
                .wrap()
                .align(Align::Center)
        }
    }
}
