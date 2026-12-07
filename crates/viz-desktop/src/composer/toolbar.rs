//! Composer footer controls for draft status and model selection.

use rune::{El, row};

use super::draft;
use crate::{
    app::Desktop,
    model_picker,
    theme::{S2, Size, Theme},
};

/// Renders draft status and the model trigger.
pub(super) fn toolbar(
    desktop: &Desktop,
    window: [f32; 2],
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let model = &desktop.model;
    let bar = row()
        .key("settings")
        .h(Size::Default.height())
        .gap(S2)
        .center_y();
    if !model.connected() {
        return bar;
    }
    let bar = if model.selection.selected().is_none() {
        draft::status(desktop, bar, theme)
    } else {
        bar
    };
    bar.children(model_picker::trigger_button(desktop, window, theme, layer))
}
