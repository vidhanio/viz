//! Unified triage shelf stack (Drafts, Working, Active, Snoozed) and the
//! bottom-anchored Settled drawer.

use rune::{El, Icon, ScrollFade, ScrollSpec, col, icon, row, text};
use rune_kit::{ScrollBar, ScrollBarStyle};
use viz_client::protocol::Shelf;

use super::{card, draft};
use crate::{
    app::Desktop,
    model::{SHELF_SETTLED, SHELF_SNOOZED, SidebarOutline},
    motion,
    theme::{ICON_SMALL, RADIUS_SM, S2, S4, S6, S8, S10, S12, Theme},
    ui,
    update::{Msg, SidebarMsg},
};

/// Maximum height of the expanded bottom-anchored Settled drawer (points).
const SETTLED_MAX_HEIGHT: f32 = 120.0;

/// Primary scrollable shelves: Drafts, Working, Active, and Snoozed. Working
/// threads sit on top, set off from the rest by a divider rather than a header.
pub(super) fn primary_shelves(
    s: &Desktop,
    outline: &SidebarOutline,
    now: i64,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let m = &s.model;
    let mut stack = motion::fold_container(
        col()
            .key("sidebar-shelves")
            .role("tree")
            .label("Threads")
            .w_full()
            .pb(S8)
            .gap(S2),
    );

    stack = stack.children(
        outline
            .drafts
            .iter()
            .map(|preview| motion::fold_row(draft::draft_card(s, preview, t))),
    );

    let mut card = |id, shelf| {
        m.summary(id).map(|thread| {
            motion::fold_row(card::thread_card(s, outline, thread, shelf, now, t, layer))
        })
    };
    stack = stack.children(
        outline
            .working
            .iter()
            .filter_map(|&id| card(id, Shelf::Working)),
    );
    if !outline.working.is_empty() && !outline.active.is_empty() {
        stack = stack.child(shelf_divider("working-divider", t));
    }
    stack = stack.children(
        outline
            .active
            .iter()
            .filter_map(|&id| card(id, Shelf::Active)),
    );
    if outline.primary_empty() {
        stack = stack.child(draft::empty_primary_state(s, t));
    }

    if !outline.snoozed.is_empty() {
        let open = m.sidebar.is_shelf_open(SHELF_SNOOZED);
        if !outline.working.is_empty() || !outline.active.is_empty() {
            stack = stack.child(shelf_divider("snoozed-divider", t));
        }
        stack = stack.child(collapsible_shelf_header(
            "shelf-snoozed-header",
            SHELF_SNOOZED,
            Some(&ui::CLOCK),
            "Snoozed",
            outline.snoozed.len(),
            open,
            28.0,
            t,
        ));
        if open {
            stack = stack.children(
                outline
                    .snoozed
                    .iter()
                    .filter_map(|&id| card(id, Shelf::Snoozed)),
            );
        }
    }

    stack
}

/// Bottom-anchored Settled drawer always visible above the sidebar footer.
pub(super) fn settled_drawer(
    s: &Desktop,
    outline: &SidebarOutline,
    now: i64,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let m = &s.model;
    let open = m.sidebar.is_shelf_open(SHELF_SETTLED);
    let total = outline.settled.len();
    let mut drawer = motion::fold_container(col().key("shelf-settled-drawer").w_full())
        .child(ui::rule(t).key("settled-rule"))
        .child(collapsible_shelf_header(
            "shelf-settled-header",
            SHELF_SETTLED,
            None,
            "Settled",
            total,
            open,
            32.0,
            t,
        ));

    if open {
        let limit = m.sidebar.settled_limit;
        let visible = outline.settled.len().min(limit);
        let remaining = total.saturating_sub(visible);
        let mut inner = col().key("shelf-settled-list").w_full().pb(S6).gap(S2);
        if total == 0 {
            inner = inner.child(
                text("No settled threads")
                    .key("settled-empty")
                    .font(t.small)
                    .color(t.faint)
                    .px(S10)
                    .py(S8),
            );
        } else {
            inner = inner.children(outline.settled[..visible].iter().filter_map(|&id| {
                m.summary(id).map(|thread| {
                    card::thread_card(s, outline, thread, Shelf::Settled, now, t, layer)
                })
            }));
            if remaining > 0 {
                inner = inner.child(
                    row()
                        .key("settled-load-more")
                        .w_full()
                        .pt(S4)
                        .center()
                        .child(
                            rune_kit::Button::new(format!("Load more ({remaining})"))
                                .variant(rune_kit::ButtonVariant::GhostMuted)
                                .control_size(crate::theme::Size::Micro.kit())
                                .on_press(|s: &mut Desktop| {
                                    s.dispatch_local(Msg::Sidebar(SidebarMsg::LoadMoreSettled));
                                })
                                .build(&t.k),
                        ),
                );
            }
        }
        let scroll = col()
            .key("shelf-settled-scroll")
            .w_full()
            .max_h(SETTLED_MAX_HEIGHT)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_anchor()
            .scroll_fade(ScrollFade::strength(S12).linear())
            .child(inner)
            .scroll_bar_styled(ScrollBarStyle::scroll_view(&t.k));
        drawer = drawer.child(motion::fold_row(scroll));
    }
    drawer
}

fn shelf_count(key: impl Into<String>, count: usize, t: &Theme) -> El {
    #[expect(
        clippy::cast_precision_loss,
        reason = "thread counts fit comfortably within f64 exact range"
    )]
    let value = count as f64;
    motion::rolling_count(
        key,
        count.to_string(),
        value,
        t.mono_micro,
        t.faint,
        true,
        &t.k,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared collapsible shelf header builder for Snoozed and Settled"
)]
fn collapsible_shelf_header(
    header_key: &'static str,
    shelf_key: &'static str,
    leading: Option<&'static Icon>,
    label: &'static str,
    count: usize,
    open: bool,
    height: f32,
    t: &Theme,
) -> El {
    let base = row()
        .key(header_key)
        .w_full()
        .h(height)
        .px(S8)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM);
    let mut header = ui::disclosure(base, open, t)
        .label(format!("{label} ({count})"))
        .press(t.pressed_wash)
        .on_press_tx(move |s: &mut Desktop, tx| {
            motion::toggle_anchored(header_key, tx);
            s.dispatch(Msg::Sidebar(SidebarMsg::ToggleShelf(shelf_key)), tx);
        });
    if let Some(glyph) = leading {
        header = header.child(icon(glyph, 13.0).color(t.faint).a11y_hidden());
    }
    header
        .child(
            text(label)
                .font(t.small_medium)
                .color(t.muted)
                .group_color(t.text)
                .a11y_hidden(),
        )
        .child(rune::spacer())
        .child(shelf_count(format!("{header_key}-count"), count, t))
        .child(ui::disclosure_chevron(open, ICON_SMALL, t))
}

fn shelf_divider(key: &'static str, t: &Theme) -> El {
    row()
        .key(key)
        .w_full()
        .px(S8)
        .py(S6)
        .a11y_hidden()
        .child(ui::rule(t))
}
