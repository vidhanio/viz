//! Empty states, loading captions, and skeleton rows.

use rune::{Align, El, col, el, row, text};

use super::radar;
use crate::theme::{EMPTY_WIDTH, HAIRLINE, ICON_SMALL, RADIUS_CONTROL, S4, S6, S8, Theme};

/// Simple centered empty state: optional mark, title, detail, and optional
/// action.
#[must_use]
pub fn empty(mark: Option<El>, title: &str, detail: &str, action: Option<El>, theme: &Theme) -> El {
    let mut body = col()
        .key("empty")
        .w_full()
        .max_w(EMPTY_WIDTH)
        .gap(S8)
        .items_center();
    if let Some(mark) = mark {
        body = body.child(mark.mb(S4));
    }
    body = body.child(text(title).font(theme.title).color(theme.text));
    if !detail.is_empty() {
        body = body.child(
            text(detail)
                .font(theme.ui)
                .color(theme.muted)
                .wrap()
                .align(Align::Center),
        );
    }
    body.children(action.map(|action| action.mt(S8)))
}

/// Compact inline empty or loading status line for comboboxes, completion
/// menus, and picker lists.
#[must_use]
pub fn list_status(message: &str, loading: bool, theme: &Theme) -> El {
    let mut line = row().gap(S8).center().role("status").label(message);
    if loading {
        line = line.child(radar(ICON_SMALL, theme.muted, theme).key("loading"));
    }
    line.child(
        text(message)
            .key("message")
            .font(theme.small)
            .color(theme.faint)
            .a11y_hidden(),
    )
}

/// Flat placeholder skeleton rows.
#[must_use]
pub fn skeleton_rows(key: &str, count: usize, row_height: f32, theme: &Theme) -> El {
    const WIDTHS: [f32; 4] = [0.92, 0.76, 0.84, 0.62];
    let mut stack = col().key(key).w_full().gap(S6).a11y_hidden();
    for i in 0..count {
        let frac = WIDTHS[i % WIDTHS.len()];
        let bar = el()
            .key(format!("{key}-{i}"))
            .w_frac(frac)
            .h(row_height)
            .radius(RADIUS_CONTROL)
            .fill(theme.surface_recessed)
            .border(HAIRLINE, theme.hairline);
        stack = stack.child(bar);
    }
    stack
}
