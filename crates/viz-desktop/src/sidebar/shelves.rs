//! Unified triage shelf stack (Drafts, Working, Active) and the
//! bottom-anchored Settled drawer.

use rune::{El, Icon, ScrollFade, ScrollSpec, col, icon, row, text};
use rune_kit_core::{ScrollBar, ScrollBarStyle};
use viz_client::triage::Shelf;

use super::{card, draft};
use crate::{
    app::Desktop,
    motion,
    state::{SHELF_SETTLED, SidebarOutline},
    theme::{ICON_SMALL, RADIUS_SM, S2, S4, S6, S8, S10, S12, Theme},
    ui,
};

/// Maximum height of the expanded bottom-anchored Settled drawer (points).
const SETTLED_MAX_HEIGHT: f32 = 120.0;

/// Primary scrollable shelves: Drafts, Working, and Active. Working
/// threads sit on top, set off from the rest by a divider rather than a header.
pub(super) fn primary_shelves(
    desktop: &Desktop,
    outline: &SidebarOutline,
    window_width: f32,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let model = &desktop.model;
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
            .map(|preview| motion::fold_row(draft::draft_card(desktop, preview, theme))),
    );

    let mut card = |(owner, id): &viz_client::workspace::ThreadTarget, shelf| {
        model.core.replica(owner).summary(*id).map(|thread| {
            motion::fold_row(card::thread_card(
                desktop,
                (owner, thread),
                outline,
                shelf,
                window_width,
                theme,
                layer,
            ))
        })
    };
    stack = stack.children(
        outline
            .working
            .iter()
            .filter_map(|id| card(id, Shelf::Working)),
    );
    if !outline.working.is_empty() && !outline.active.is_empty() {
        stack = stack.child(shelf_divider("working-divider", theme));
    }
    stack = stack.children(
        outline
            .active
            .iter()
            .filter_map(|id| card(id, Shelf::Active)),
    );
    if outline.primary_empty() {
        stack = stack.child(draft::empty_primary_state(desktop, theme));
    }

    stack
}

/// Bottom-anchored Settled drawer always visible above the sidebar footer.
#[expect(
    clippy::too_many_lines,
    reason = "the settled drawer composes its summary, rows, and expand control"
)]
pub(super) fn settled_drawer(
    desktop: &Desktop,
    outline: &SidebarOutline,
    window_width: f32,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let model = &desktop.model;
    let open = model.sidebar.is_shelf_open(SHELF_SETTLED);
    let total = outline.settled.len();
    let mut drawer = motion::fold_container(col().key("shelf-settled-drawer").w_full())
        .child(ui::rule(theme).key("settled-rule"))
        .child(collapsible_shelf_header(
            "shelf-settled-header",
            SHELF_SETTLED,
            None,
            "Settled",
            total,
            open,
            32.0,
            theme,
        ));

    if open {
        let limit = model.sidebar.settled_limit;
        let visible = outline.settled.len().min(limit);
        let remaining = total.saturating_sub(visible);
        let mut inner = col().key("shelf-settled-list").w_full().pb(S6).gap(S2);
        if total == 0 {
            inner = inner.child(
                text("No settled threads")
                    .key("settled-empty")
                    .font(theme.small)
                    .color(theme.faint)
                    .px(S10)
                    .py(S8),
            );
        } else {
            inner = inner.children(outline.settled[..visible].iter().filter_map(|(owner, id)| {
                model.core.replica(owner).summary(*id).map(|thread| {
                    card::thread_card(
                        desktop,
                        (owner, thread),
                        outline,
                        Shelf::Settled,
                        window_width,
                        theme,
                        layer,
                    )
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
                            rune_kit_core::Button::new(format!("Load more ({remaining})"))
                                .variant(rune_kit_core::ButtonVariant::GhostMuted)
                                .control_size(crate::theme::Size::Micro.kit())
                                .on_press(|desktop: &mut Desktop| {
                                    desktop.sidebar_load_more_settled();
                                })
                                .build(&theme.kit),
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
            .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit));
        drawer = drawer.child(motion::fold_row(scroll));
    }
    drawer
}

fn shelf_count(key: impl Into<String>, count: usize, theme: &Theme) -> El {
    #[expect(
        clippy::cast_precision_loss,
        reason = "thread counts fit comfortably within f64 exact range"
    )]
    let value = count as f64;
    motion::RollingCount::new(key, count.to_string(), value, theme.mono_micro, theme.faint)
        .align(motion::RollingAlign::Trailing)
        .build(&theme.kit)
}

#[expect(
    clippy::too_many_arguments,
    reason = "collapsible shelf header builder for Settled"
)]
fn collapsible_shelf_header(
    header_key: &'static str,
    shelf_key: &'static str,
    leading: Option<&'static Icon>,
    label: &'static str,
    count: usize,
    open: bool,
    height: f32,
    theme: &Theme,
) -> El {
    let base = row()
        .key(header_key)
        .w_full()
        .h(height)
        .px(S8)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM);
    let mut header = ui::disclosure(base, open, theme)
        .label(format!("{label} ({count})"))
        .press(theme.pressed_wash)
        .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
            motion::toggle_anchored(header_key, tx);
            desktop.sidebar_toggle_shelf(shelf_key, tx);
        });
    if let Some(glyph) = leading {
        header = header.child(icon(glyph, 13.0).color(theme.faint).a11y_hidden());
    }
    header
        .child(
            text(label)
                .font(theme.small_medium)
                .color(theme.muted)
                .group_color(theme.text)
                .a11y_hidden(),
        )
        .child(rune::spacer())
        .child(shelf_count(format!("{header_key}-count"), count, theme))
        .child(ui::disclosure_chevron(open, ICON_SMALL, theme))
}

fn shelf_divider(key: &'static str, theme: &Theme) -> El {
    row()
        .key(key)
        .w_full()
        .px(S8)
        .py(S6)
        .a11y_hidden()
        .child(ui::rule(theme))
}
