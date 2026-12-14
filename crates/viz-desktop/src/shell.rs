//! Window shell layout with explicit slots for `sidebar`, `toolbar`, `main`,
//! and `overlays`.

use std::time::Duration;

use rune::{El, col, el};
use rune_kit_core::{
    Toast, ToastRegion,
    shell::{SidebarPeek, SidebarToggle, SplitView, Toolbar},
};

use crate::{
    app::Desktop,
    keymap::Bind,
    motion,
    theme::{HAIRLINE, S8, S12, SIDEBAR_PAD, Size, TOOLBAR_HEIGHT, Theme},
    ui,
};

/// The sidebar toggle's tooltip chord; the toggle borrows it for `'static`.
static SIDEBAR_CHORD: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| Bind::Sidebar.label());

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
#[expect(
    clippy::too_many_lines,
    reason = "the application shell composes its panes, overlays, and window chrome in one tree"
)]
pub fn build(
    desktop: &Desktop,
    slots: ShellSlots,
    titlebar_inset: f32,
    reduced: bool,
    theme: &Theme,
) -> El {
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
            .children(
                (!crate::home::is_active(&desktop.model))
                    .then(|| ui::rule(theme).key("header-rule")),
            )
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
    if desktop.widgets.sidebar_pane.is_resizing() {
        sidebar = sidebar.child(
            el().key("sidebar-resize-accent")
                .pin(None, Some(-TOOLBAR_HEIGHT), Some(-SIDEBAR_PAD), Some(0.0))
                .w(HAIRLINE)
                .fill(theme.accent)
                .a11y_hidden(),
        );
    }
    let mut split = SplitView::new(main)
        .sidebar(
            &desktop.widgets.sidebar_pane,
            |desktop: &mut Desktop| &mut desktop.widgets.sidebar_pane,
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
                .unread(desktop.model.has_unread()),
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
        if desktop.widgets.inspector_pane.is_resizing() {
            inspector = inspector.child(
                el().key("inspector-resize-accent")
                    .pin(Some(0.0), Some(0.0), None, Some(0.0))
                    .w(HAIRLINE)
                    .fill(theme.accent)
                    .a11y_hidden(),
            );
        }
        split = split.inspector(
            &desktop.widgets.inspector_pane,
            |desktop: &mut Desktop| &mut desktop.widgets.inspector_pane,
            inspector,
        );
    }
    let split = split.build(&theme.shell);
    overlays.extend(toasts(desktop, theme));
    popup_menu(desktop, theme, &mut overlays);
    rune_kit_core::root(split, overlays).hover_motion_within(motion::INSTANT, motion::HOVER_OUT)
}

/// Holds a context menu Rune can't show natively, replacing any still open.
pub fn open_popup_menu(desktop: &mut Desktop, request: rune::PopupMenuRequest, _: &mut rune::Tx) {
    desktop.widgets.popup_menu = Some(request);
}

/// Draws the pending [`open_popup_menu`] request in-window.
fn popup_menu(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) {
    let Some(request) = &desktop.widgets.popup_menu else {
        return;
    };
    let anchor = rune_kit_core::Menu::from_popup_menu(
        "popup-menu",
        request,
        |desktop: &mut Desktop, picked, tx: &mut rune::Tx| {
            desktop.widgets.popup_menu = None;
            tx.resolve_popup_menu(picked);
        },
    )
    .build(&theme.overlay, layer);
    layer.push(anchor);
}

/// The floating toast stack, including triage undo toasts, when non-empty.
fn toasts(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let entries = desktop.widgets.toasts.entries();
    if entries.is_empty() {
        return None;
    }
    let start = entries
        .len()
        .saturating_sub(rune_kit_core::toast_stack::VISIBLE);
    let region = entries[start..]
        .iter()
        .fold(ToastRegion::new(), |region, entry| {
            let id = entry.id;
            let mut card = Toast::new(format!("toast-{id}"), &entry.options.title)
                .lead(entry.options.tone.mark(theme))
                .on_close(move |desktop: &mut Desktop| desktop.dismiss_toast_local(id));
            if let Some(detail) = &entry.options.detail {
                card = card.description(detail);
            }
            if let Some(undo) = entry.options.undo.clone() {
                card = card.action(
                    &theme.overlay,
                    "Undo",
                    true,
                    move |desktop: &mut Desktop, tx| {
                        desktop.dismiss_toast(id, tx);
                        desktop.sidebar_undo_triage(undo.clone(), tx);
                    },
                );
            }
            region.toast(card.build(&theme.overlay))
        });
    let region = region.build(&theme.kit);
    let region = if entries[start..]
        .iter()
        .any(|entry| entry.options.undo.is_some())
    {
        region.pin(None, None, Some(32.0), Some(128.0))
    } else {
        region
    };
    Some(region.on_hover_change(|desktop: &mut Desktop, inside, tx| {
        desktop.toast_hover(inside, tx);
        tx.live_only();
    }))
}
