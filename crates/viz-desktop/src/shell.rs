//! Window shell layout with explicit slots for `sidebar`, `toolbar`, `main`,
//! and `overlays`.

use std::time::Duration;

use rune::{El, col, el};
use rune_kit::{
    Toast, ToastRegion,
    shell::{SidebarPeek, SidebarToggle, SplitView, Toolbar},
};

use crate::{
    app::Desktop,
    motion,
    state::chord::Chord,
    theme::{HAIRLINE, S8, S12, SIDEBAR_PAD, Size, TOOLBAR_HEIGHT, Theme},
    ui,
};

/// The sidebar toggle's tooltip chord; the toggle borrows it for `'static`.
static SIDEBAR_CHORD: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| Chord::Sidebar.label());

/// Explicit structural slots composed by the desktop window shell.
pub struct ShellSlots {
    /// Leading workspace sidebar content.
    pub sidebar: El,
    /// Top toolbar inside the main panel.
    pub toolbar: Toolbar,
    /// Primary thread or home content (timeline + composer).
    pub main: El,
    /// Optional trailing thread inspector & Git changes pane.
    pub inspector: Option<El>,
    /// Popovers, menus, dialogs, palette, and sheets rendered above the shell.
    pub overlays: Vec<El>,
}

/// Composes `slots` into the root window element with pane motion, titlebar
/// insets, drag guards, resize accent hairlines, and floating toasts.
pub fn build(s: &Desktop, slots: ShellSlots, titlebar_inset: f32, reduced: bool, t: &Theme) -> El {
    let ShellSlots {
        sidebar,
        toolbar,
        main,
        inspector,
        mut overlays,
    } = slots;
    let main = motion::stable_content(
        col()
            .w_full()
            .h_full()
            .min_h(0.0)
            .mt(crate::header::CHAT_HEADER_HEIGHT - TOOLBAR_HEIGHT)
            .children((!crate::home::is_active(&s.model)).then(|| ui::rule(t).key("header-rule")))
            .child(main.grow(1.0)),
    );
    let mut sidebar = sidebar.child(
        ui::drag_guard("sidebar-drag-guard")
            .pin(
                Some(-SIDEBAR_PAD),
                Some(-TOOLBAR_HEIGHT),
                Some(-SIDEBAR_PAD),
                None,
            )
            .h(TOOLBAR_HEIGHT),
    );
    if s.widgets.sidebar_pane.is_resizing() {
        sidebar = sidebar.child(
            el().key("sidebar-resize-accent")
                .pin(None, Some(-TOOLBAR_HEIGHT), Some(-SIDEBAR_PAD), Some(0.0))
                .w(HAIRLINE)
                .fill(t.accent)
                .a11y_hidden(),
        );
    }
    let mut split = SplitView::new(main)
        .sidebar(
            &s.widgets.sidebar_pane,
            |s: &mut Desktop| &mut s.widgets.sidebar_pane,
            sidebar,
        )
        .toolbar(toolbar)
        .titlebar_inset(titlebar_inset)
        .frame_inset(0.0)
        .toolbar_in_panel()
        .sidebar_padding(SIDEBAR_PAD, SIDEBAR_PAD)
        .sidebar_toggle(
            SidebarToggle::new()
                .size(Size::Compact.kit())
                .edge(S12)
                .gap(S8)
                .shortcut(&SIDEBAR_CHORD)
                .unread(s.model.has_unread()),
        )
        .sidebar_peek(
            SidebarPeek::new()
                .edge(6.0, Duration::from_millis(40))
                .toggle_delay(Duration::from_millis(80))
                .reduced_motion_fade(0.12),
        )
        .pane_motion(motion::pane_motion())
        .reduced_motion(reduced);
    if let Some(mut inspector) = inspector {
        if s.widgets.inspector_pane.is_resizing() {
            inspector = inspector.child(
                el().key("inspector-resize-accent")
                    .pin(Some(0.0), Some(0.0), None, Some(0.0))
                    .w(HAIRLINE)
                    .fill(t.accent)
                    .a11y_hidden(),
            );
        }
        split = split.inspector(
            &s.widgets.inspector_pane,
            |s: &mut Desktop| &mut s.widgets.inspector_pane,
            inspector,
        );
    }
    let split = split.build(&t.shell);
    overlays.extend(toasts(s, t));
    popup_menu(s, t, &mut overlays);
    rune_kit::root(split, overlays).hover_motion_within(motion::INSTANT, motion::HOVER_OUT)
}

/// Holds a context menu Rune can't show natively, replacing any still open.
pub fn open_popup_menu(s: &mut Desktop, request: rune::PopupMenuRequest, _: &mut rune::Tx) {
    s.widgets.popup_menu = Some(request);
}

/// Draws the pending [`open_popup_menu`] request in-window.
fn popup_menu(s: &Desktop, t: &Theme, layer: &mut Vec<El>) {
    let Some(request) = &s.widgets.popup_menu else {
        return;
    };
    let anchor = rune_kit::Menu::from_popup_menu(
        "popup-menu",
        request,
        |s: &mut Desktop, picked, tx: &mut rune::Tx| {
            s.widgets.popup_menu = None;
            tx.resolve_popup_menu(picked);
        },
    )
    .build(&t.overlay, layer);
    layer.push(anchor);
}

/// The floating toast stack, including triage undo toasts, when non-empty.
fn toasts(s: &Desktop, t: &Theme) -> Option<El> {
    let entries = s.widgets.toasts.entries();
    if entries.is_empty() {
        return None;
    }
    let start = entries.len().saturating_sub(rune_kit::toast_stack::VISIBLE);
    let region = entries[start..]
        .iter()
        .fold(ToastRegion::new(), |region, entry| {
            let id = entry.id;
            let mut card = Toast::new(format!("toast-{id}"), &entry.options.title)
                .lead(entry.options.tone.mark(t))
                .on_close(move |s: &mut Desktop| s.dismiss_toast_local(id));
            if let Some(detail) = &entry.options.detail {
                card = card.description(detail);
            }
            if let Some(undo) = entry.options.undo.clone() {
                card = card.action(&t.overlay, "Undo", true, move |s: &mut Desktop, tx| {
                    s.dismiss_toast(id, tx);
                    s.sidebar_undo_triage(undo.clone(), tx);
                });
            }
            region.toast(card.build(&t.overlay))
        });
    let region = region.build(&t.k);
    let region = if entries[start..]
        .iter()
        .any(|entry| entry.options.undo.is_some())
    {
        region.pin(None, None, Some(32.0), Some(128.0))
    } else {
        region
    };
    Some(region.on_hover_change(|s: &mut Desktop, inside, tx| {
        s.toast_hover(inside, tx);
        tx.live_only();
    }))
}
