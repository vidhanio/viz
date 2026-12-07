//! Per-thread composer, inline chips, attachments strip, tucked completion
//! drawers, and Home context strip.

mod actions;
pub mod attachments;
mod branch_picker;
mod completion;
pub mod context_strip;
mod draft;
mod editor;

pub mod markdown;
mod menus;
mod ops;
mod queued;
mod toolbar;

pub use ops::COMPLETION_LIST;
use rune::{El, col};

use crate::{
    app::Desktop,
    theme::{S16, Theme},
    ui,
};

/// Renders the bottom-docked composer stack (queued messages, tucked request
/// dock, and composer card, with the completion popup in `layer`) when an
/// active thread is selected.
pub fn composer(
    desktop: &Desktop,
    window: [f32; 2],
    theme: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    let model = &desktop.model;
    model.selection.selected()?;
    let mut column = col().w_full();
    if let Some(queued) = queued::stack(desktop, theme) {
        column = column.child(queued);
    }
    if let Some(drawer) = crate::requests::dock(desktop, theme) {
        column = column.child(drawer);
    }
    menus::popup(desktop, window[0], theme, layer);
    let card = editor::card(desktop, false, window, theme, layer);
    Some(ui::reading(column.child(card)).key("composer").pb(S16))
}

/// Renders the Home screen centered composer card, its completion popup, and
/// bottom Context Strip.
pub fn home_composer(
    desktop: &Desktop,
    lane_width: f32,
    window: [f32; 2],
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let column = col().key("home-composer").w_full();
    menus::popup(desktop, window[0], theme, layer);
    let card = editor::card(desktop, true, window, theme, layer);
    let strip = context_strip::home_strip(desktop, lane_width, theme, layer);
    column.child(card).child(strip)
}
