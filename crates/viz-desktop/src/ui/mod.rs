//! Shared flat base16 UI primitives for `viz-desktop`.
//!
//! Every component takes a [`crate::theme::Size`] or semantic variant, owns its
//! internal insets, implements every interactive state (rest, hover, active,
//! keyboard focus ring, selected, disabled, loading, empty, error), and rides
//! on [`crate::motion`]. Views compose these primitives without inventing
//! ad-hoc buttons, inputs, rows, or overlays.

mod badge;
mod dialog;
mod feedback;
pub mod gallery;

mod entity;
mod icons;
mod project_icon;
mod row;
mod surface;

use rune::{Color, El, Key, KeyEvent, Tx, el, text};
use rune_kit::Loader;

#[expect(
    unused_imports,
    reason = "complete ui component API is exported for feature views and gallery"
)]
pub use self::{
    badge::{
        Tone, diff_stat, diff_stat_rolling, dot, github_state, pr_state, toggle_chip, toggle_tint,
        tooltip_text, with_tooltip,
    },
    dialog::{DialogForm, dialog_actions, dialog_body, dialog_cancel, dialog_subject, sheet},
    entity::{EntityInk, EntityKind, EntityPalette},
    feedback::{
        EmptyState, LoadingDelay, empty, empty_state, list_status, loading_state, skeleton_rows,
    },
    icons::{
        AGENT, ANTIGRAVITY, ARCHIVE, ARROW_DOWN, ARROW_LEFT, ARROW_RIGHT, ARROW_UP, BOT, BRAIN,
        CHECK, CHEVRON, CHEVRON_OPEN, CHEVRON_UP, CHEVRONS_UP_DOWN, CIRCLE_ALERT, CIRCLE_CHECK,
        CIRCLE_DASHED, CIRCLE_DOT, CIRCLE_STOP, CIRCLE_X, CLAUDE, CLOCK, CLOSE, CODEX, COLUMNS2,
        COMPOSE, COPY, CORNER_UP_RIGHT, CPU, DOWNLOAD, EXTERNAL_LINK, EYE, EYE_OFF, FILE,
        FILE_DIFF, FILE_EDIT, FILE_READ, FLAME, FOLDER, FOLDER_CODE, FOLDER_GIT2, FOLDER_OPEN,
        FOLDER_PLUS, FOLDER_TREE, GIT_BRANCH, GIT_BRANCH_PLUS, GIT_COMMIT, GIT_FORK, GIT_MERGE,
        GLOBE, HARNESS, INBOX, INFO, LAPTOP, LAYERS, LINK, LIST_FILTER, LIST_PLUS, LOCK, MAIL,
        MAIL_OPEN, MESSAGE_SQUARE_DASHED, MINIMIZE2, MINUS, MONITOR, MORE, OMP, PAPERCLIP, PENCIL,
        PI, PIN, PIN_OFF, PLUS, PR_CLOSED, PR_DRAFT, PR_OPEN, REDO2, REFRESH_CW, REPLY, ROTATE_CCW,
        ROTATE_CW, SEARCH, SERVER, SETTINGS, SHIELD, SHIELD_CHECK, SIDEBAR, SPARKLES, SQUARE_MENU,
        STAR, STAR_FILLED, STOP, TERMINAL, TEXT_WRAP, THREAD, TIMER, TRASH, TRIANGLE_ALERT, UNLOCK,
        UPLOAD, WRENCH, ZAP, harness_glyph, harness_icon, harness_mark, kit_glyphs, swap_kit_icon,
    },
    project_icon::{
        no_project_mark, project_color, project_color_index, project_icon, project_initials,
        project_mark, project_monogram,
    },
    row::{ListRow, RowDensity, list_header, list_row},
    surface::{
        Card, ComboboxShell, MENU_INSET, MENU_WIDTH, MODEL_TRIGGER_MAX, ScrollMode,
        anchored_popover, combobox_shell, hint_bar, menu_items, popover_frame, scroll_viewport,
        tucked_drawer,
    },
};
use crate::{
    theme::{HAIRLINE, ICON, ICON_SMALL, READING_INSET, READING_WIDTH, Theme},
    update::NavKey,
};

/// Platform command modifier display label (`⌘` on macOS, `Ctrl` elsewhere).
pub const COMMAND_KEY: &str = if cfg!(target_os = "macos") {
    "⌘"
} else {
    "Ctrl"
};

/// The sidebar toggle's shortcut, as its tooltip shows it.
pub const SIDEBAR_SHORTCUT: &str = if cfg!(target_os = "macos") {
    "⌘B"
} else {
    "Ctrl+B"
};

/// Formats a command-key shortcut for tooltips (`⌘N` on macOS, `Ctrl+N`
/// elsewhere).
pub fn shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("{COMMAND_KEY}{key}")
    } else {
        format!("{COMMAND_KEY}+{key}")
    }
}

/// A horizontal hairline across its parent, snapped to whole device pixels.
pub fn rule(t: &Theme) -> El {
    rune::hairline(t.hairline).w_full().a11y_hidden()
}

/// A section title: small, medium, muted.
pub fn section(label: &str, t: &Theme) -> El {
    text(label).font(t.small_medium).color(t.muted)
}

/// A glyph centered in an icon-wide box one line tall, so it sits on the first
/// line of the text beside it.
pub fn lead(mark: El, line: f32) -> El {
    el().size(ICON, line).center().child(mark).a11y_hidden()
}

/// The centered reading column's frame; its parent owns vertical spacing.
pub fn reading(child: El) -> El {
    rune::col()
        .w_full()
        .px(READING_INSET)
        .items_center()
        .child(child.w_full().max_w(READING_WIDTH))
}

/// Blocks window dragging over toolbar and header bands without eating control
/// clicks.
pub fn drag_guard(key: &str) -> El {
    el().key(key).no_window_drag().a11y_hidden()
}

/// Circular ring spinner (`rune_kit::Loader`), paused at 12 o'clock under
/// reduced motion.
pub fn radar(size: f32, color: Color, t: &Theme) -> El {
    Loader::new().size(size).color(color).build(&t.k)
}

/// Accent circular spinner at [`ICON_SMALL`] size.
pub fn spinner(t: &Theme) -> El {
    radar(ICON_SMALL, t.accent, t)
}

/// Makes `row` an expand/collapse control: button role, `expanded` state,
/// hover wash and group, and a keyboard focus ring. Callers add the
/// [`disclosure_chevron`], layout, and press handler.
pub fn disclosure(row: El, open: bool, t: &Theme) -> El {
    row.role("button")
        .expanded(open)
        .hover(t.hover_wash)
        .hover_group()
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
}

/// The right-pointing chevron of a [`disclosure`] that turns down when open.
pub fn disclosure_chevron(open: bool, size: f32, t: &Theme) -> El {
    crate::motion::chevron(&CHEVRON, size, open, std::f32::consts::FRAC_PI_2)
        .key("chevron")
        .color(t.faint)
        .group_color(t.text)
        .a11y_hidden()
}

/// Decodes shared list-navigation keys (`Up`/`Down`, `Ctrl+N`/`Ctrl+P`,
/// `Enter` with repeat guard, and `Escape`) for searchable pickers and
/// comboboxes while ignoring IME preedit and unrelated modifiers.
pub fn nav_key(ev: &KeyEvent, has_preedit: bool, tx: &Tx) -> Option<NavKey> {
    if has_preedit || ev.mods.cmd || ev.mods.alt || ev.mods.shift || ev.mods.logo {
        return None;
    }
    if ev.mods.ctrl {
        return ctrl_nav_key(&ev.key);
    }
    match ev.key {
        Key::Down => Some(NavKey::Down),
        Key::Up => Some(NavKey::Up),
        Key::Enter if !tx.key_repeat() => Some(NavKey::Enter),
        Key::Escape => Some(NavKey::Escape),
        _ => None,
    }
}

/// Decodes Emacs-style `Ctrl+N` / `Ctrl+P` list navigation keys.
pub fn ctrl_nav_key(key: &Key) -> Option<NavKey> {
    match key {
        Key::Text(t) if t.eq_ignore_ascii_case("n") => Some(NavKey::Down),
        Key::Text(t) if t.eq_ignore_ascii_case("p") => Some(NavKey::Up),
        Key::Command('n' | 'N') => Some(NavKey::Down),
        Key::Command('p' | 'P') => Some(NavKey::Up),
        _ => None,
    }
}

/// Selectable wrapped monospace code block body.
pub fn code(body: &str, t: &Theme) -> El {
    text(body)
        .font(t.mono)
        .color(t.text)
        .wrap_anywhere()
        .w_full()
        .selectable(true)
        .selection_color(t.k.selection())
}
