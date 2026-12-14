//! Option lists for [`super::combobox_shell`] pickers, on
//! [`rune_kit_core::PopupList`]: the list builds only its mounted rows, scrolls the
//! highlighted one into view, and moves the highlight with the pointer, while
//! focus and typing stay in the picker's search field.

use rune::{El, icon, row, text};
use rune_kit_core::{PopupList, PopupRowMetrics};

use super::{CHECK, MENU_INSET};
use crate::{
    app::Desktop,
    theme::{ICON_SMALL, RADIUS_XS, S8, Theme},
};

/// Builds `list` inside the shell's [`MENU_INSET`] padding, every row
/// `row_height` tall, the list at most `max_height` with its padding.
#[must_use]
pub fn option_list(
    list: PopupList<Desktop>,
    row_height: f32,
    max_height: f32,
    theme: &Theme,
) -> El {
    let mut kit = theme.overlay.clone();
    kit.metrics.popup_row = Some(PopupRowMetrics {
        selected_fill: None,
        height: row_height,
        radius: RADIUS_XS,
    });
    let list = list
        .max_height(max_height - MENU_INSET - MENU_INSET)
        .build_list(&kit);
    rune::col().w_full().padding(MENU_INSET).child(list)
}

/// The element key of row `id` in the option list keyed `list`, for a search
/// field's `active_descendant`.
pub fn option_key(list: &str, id: impl std::fmt::Display) -> String {
    format!("{list}-option-{id}")
}

/// A single-line option title, stronger while the row is highlighted.
#[must_use]
pub fn option_title(title: &str, active: bool, theme: &Theme) -> El {
    text(title)
        .font(theme.panel_row)
        .color(if active {
            theme.text_strong
        } else {
            theme.text
        })
        .truncate()
        .help_when_truncated(title)
}

/// Trailing row content: a quiet `detail` and a check on the chosen option.
#[must_use]
pub fn option_trailing(detail: Option<&str>, chosen: bool, theme: &Theme) -> El {
    row()
        .gap(S8)
        .center_y()
        .children(detail.map(|detail| text(detail).font(theme.mono_micro).color(theme.faint)))
        .children(chosen.then(|| icon(&CHECK, ICON_SMALL).color(theme.accent_text)))
        .a11y_hidden()
}
