//! Structured file-search and web-search match inspector card for expanded
//! search tool rows.

use rune::{El, ScrollSpec, Tx, col, icon, row, text};
use rune_kit_core::{ScrollBar, ScrollBarStyle};
use viz_client::protocol::SearchMatch;

use super::file_preview::line_range;
use crate::{
    app::Desktop,
    state::{ToolRow, plural, relative_path},
    theme::{HAIRLINE, ICON_SMALL, RADIUS_CONTROL, RADIUS_SM, S2, S4, S6, S8, S10, Theme},
    ui::{self},
};

/// Maximum search match list height (`240pt`).
const SEARCH_MAX_H: f32 = 240.0;

/// Renders a scrollable card of parsed file or URL matches for `tool`.
pub fn search_inspector(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> El {
    let header = row()
        .key("search-header")
        .w_full()
        .px(S10)
        .py(S6)
        .gap(S8)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            rune_kit_core::Badge::new(&tool.summary)
                .variant(rune_kit_core::BadgeVariant::Subtle)
                .build(&theme.kit)
                .key("query"),
        )
        .child(
            text(format!(
                "{} {}",
                tool.search_matches().len(),
                plural(tool.search_matches().len(), "match", "matches")
            ))
            .font(theme.micro)
            .color(theme.faint),
        );

    let list = col().w_full().padding(S6).gap(S2).children(
        tool.search_matches()
            .iter()
            .enumerate()
            .map(|(i, hit)| search_hit_row(desktop, i, hit, theme)),
    );

    col()
        .key("search-card")
        .w_full()
        .radius(RADIUS_CONTROL)
        .fill(theme.surface)
        .border(HAIRLINE, theme.hairline)
        .clip_rounded(RADIUS_CONTROL)
        .child(header)
        .child(ui::rule(theme))
        .child(
            col()
                .key("search-scroll")
                .w_full()
                .max_h(SEARCH_MAX_H)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(list)
                .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit)),
        )
}

#[expect(
    clippy::too_many_lines,
    reason = "one search hit row composes its source icon, excerpt, and jump action"
)]
fn search_hit_row(desktop: &Desktop, index: usize, hit: &SearchMatch, theme: &Theme) -> El {
    let (display, snippet, glyph, link) = match hit {
        SearchMatch::Web { url, snippet } => (url.clone(), snippet, &ui::EXTERNAL_LINK, true),
        SearchMatch::File { target, snippet } => {
            let path = &target.path;
            let rel = relative_path(&desktop.model, path);
            let display = target
                .location
                .line
                .map_or_else(|| rel.to_owned(), |line| format!("{rel}:{line}"));
            (display, snippet, ui::file_icon(path), false)
        }
    };
    let mut hit_row = row()
        .key(format!("hit-{index}"))
        .w_full()
        .px(S6)
        .py(S4)
        .gap(S8)
        .center_y()
        .radius(RADIUS_SM)
        .child(icon(glyph, ICON_SMALL).color(theme.muted).a11y_hidden())
        .child(
            text(display)
                .font(theme.mono_small)
                .color(if link { theme.accent_text } else { theme.text })
                .truncate()
                .shrink(),
        );
    if !snippet.is_empty() {
        hit_row = hit_row.child(
            text(snippet)
                .font(theme.mono_small)
                .color(theme.muted)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    if let SearchMatch::Web { url, .. } = hit {
        let url = url.clone();
        hit_row = hit_row
            .role("link")
            .label(&url)
            .hover(theme.hover_wash)
            .focusable(true)
            .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
            .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_open_url(&url, tx);
            });
    } else if let SearchMatch::File { target, .. } = hit {
        let path = target.path.clone();
        let lines = line_range(target.location);
        hit_row = hit_row
            .role("button")
            .label(format!("Preview {path}"))
            .hover(theme.hover_wash)
            .focusable(true)
            .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
            .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_open_file_preview(path.clone(), lines, tx);
            });
    }
    hit_row
}
