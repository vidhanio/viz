//! A draft's status in the composer toolbar before the runner's own controls.

use rune::El;

use crate::{
    app::Desktop,
    theme::{S8, Size, Theme},
    ui,
};

/// Why a draft has no model controls yet: its session is opening, or no
/// harness is configured. Harness choice lives in the model picker's rail.
pub(super) fn status(desktop: &Desktop, bar: El, theme: &Theme) -> El {
    if desktop.model.launch_sending() {
        return bar
            .gap(S8)
            .child(ui::lead(ui::spinner(theme), Size::Default.height()))
            .child(ui::section("Opening session…", theme));
    }
    if desktop.model.harnesses().is_empty() {
        return bar.child(ui::section("No harness configured", theme));
    }
    bar
}
