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

mod entity;
mod file_icons;
mod icons;
mod options;
mod project_icon;
mod row;
mod surface;

use rune::{Color, El, Key, KeyEvent, Tx, el, text};
use rune_kit::Loader;

pub use self::{
    badge::{Tone, diff_stat, diff_stat_rolling, dot, toggle_chip, toggle_tint, with_tooltip},
    dialog::{DialogForm, sheet},
    entity::{EntityInk, EntityKind, EntityPalette},
    feedback::{empty, list_status, skeleton_rows},
    file_icons::{file_icon, language_icon},
    icons::{
        AGENT, ARCHIVE, ARROW_DOWN, ARROW_LEFT, ARROW_RIGHT, ARROW_UP, BOT, BRAIN, CHECK, CHEVRON,
        CHEVRON_OPEN, CHEVRON_UP, CHEVRONS_UP_DOWN, CIRCLE_ALERT, CIRCLE_CHECK, CIRCLE_DASHED,
        CIRCLE_STOP, CLOSE, COMPOSE, COPY, CORNER_UP_RIGHT, CPU, DOWNLOAD, EXTERNAL_LINK, EYE,
        FILE, FLAME, FOLDER, FOLDER_CODE, FOLDER_GIT2, FOLDER_OPEN, FOLDER_PLUS, FOLDER_TREE,
        GIT_BRANCH, GIT_BRANCH_PLUS, GLOBE, INBOX, INFO, LAPTOP, LINK, LIST_FILTER, MAIL,
        MAIL_OPEN, MESSAGE_SQUARE_DASHED, MINIMIZE2, MINUS, MONITOR, MORE, PANEL_RIGHT, PAPERCLIP,
        PENCIL, PLUS, REDO2, REFRESH_CW, REPLY, ROTATE_CCW, ROTATE_CW, SEARCH, SERVER, SETTINGS,
        SIDEBAR, SPARKLES, STAR, STAR_FILLED, STOP, TERMINAL, TEXT_WRAP, THREAD, TIMER, TRASH,
        TRIANGLE_ALERT, WRENCH, ZAP, harness_icon, harness_mark, kit_glyphs, swap_kit_icon,
    },
    options::{option_key, option_list, option_title, option_trailing},
    project_icon::{project_icon, project_mark},
    row::{RowDensity, list_header, list_row},
    surface::{
        Card, ComboboxShell, MENU_INSET, MENU_WIDTH, MODEL_TRIGGER_MAX, ScrollMode,
        anchored_popover, combobox_shell, hint_bar, image_lightbox, menu_items,
        nested_popover_frame, overlay_surface, picker_chevron, picker_trigger, popover_frame,
        scroll_viewport, tucked_drawer,
    },
};
use crate::{
    keymap::Chord,
    theme::{HAIRLINE, ICON, ICON_SMALL, READING_INSET, READING_WIDTH, Theme},
};

/// Keyboard navigation key for popovers, comboboxes, and completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    /// Move highlight up.
    Up,
    /// Move highlight down.
    Down,
    /// Step selection left (e.g., model thinking levels).
    Left,
    /// Step selection right (e.g., model thinking levels).
    Right,
    /// Activate highlighted choice.
    Enter,
    /// Complete highlighted choice.
    Tab,
    /// Dismiss active menu or completion.
    Escape,
}

/// Keycaps for `chord` in an overlay surface.
#[must_use]
pub fn keybind(chord: Chord, t: &Theme) -> El {
    rune_kit::Keybind::new(&chord.keycaps()).build(&t.overlay)
}

/// A horizontal hairline across its parent, snapped to whole device pixels.
#[must_use]
pub fn rule(t: &Theme) -> El {
    rune::hairline(t.hairline).w_full().a11y_hidden()
}

/// A section title: small, medium, muted.
#[must_use]
pub fn section(label: &str, t: &Theme) -> El {
    text(label).font(t.small_medium).color(t.muted)
}

/// A glyph centered in an icon-wide box one line tall, so it sits on the first
/// line of the text beside it.
#[must_use]
pub fn lead(mark: El, line: f32) -> El {
    el().size(ICON, line).center().child(mark).a11y_hidden()
}

/// The centered reading column's frame; its parent owns vertical spacing.
#[must_use]
pub fn reading(child: El) -> El {
    rune::col()
        .w_full()
        .px(READING_INSET)
        .items_center()
        .child(child.w_full().max_w(READING_WIDTH))
}

/// Blocks window dragging over toolbar and header bands without eating control
/// clicks.
#[must_use]
pub fn drag_guard(key: &str) -> El {
    el().key(key).no_window_drag().a11y_hidden()
}

/// Circular ring spinner (`rune_kit::Loader`), paused at 12 o'clock under
/// reduced motion.
#[must_use]
pub fn radar(size: f32, color: Color, t: &Theme) -> El {
    Loader::new().size(size).color(color).build(&t.k)
}

/// Accent circular spinner at [`ICON_SMALL`] size.
#[must_use]
pub fn spinner(t: &Theme) -> El {
    radar(ICON_SMALL, t.accent, t)
}

/// Makes `row` an expand/collapse control: button role, `expanded` state,
/// hover wash and group, and a keyboard focus ring. Callers add the
/// [`disclosure_chevron`], layout, and press handler.
#[must_use]
pub fn disclosure(row: El, open: bool, t: &Theme) -> El {
    row.role("button")
        .expanded(open)
        .hover(t.hover_wash)
        .hover_group()
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
}

/// Button state for a two-state toggle that opens nothing (a chosen answer,
/// an active edit): the pressed fill while `on`, unless `disabled`.
///
/// Pair it with `.checked(on)` on the built element so assistive technology
/// reads `aria-pressed`. `expanded` is for menu and popover triggers; on a
/// toggle it announced a collapsed popup that does not exist.
#[must_use]
pub const fn toggle_state(on: bool, disabled: bool) -> rune_kit::State {
    if disabled {
        rune_kit::State::Disabled
    } else if on {
        rune_kit::State::Pressed
    } else {
        rune_kit::State::Rest
    }
}

/// The right-pointing chevron of a [`disclosure`] that turns down when open.
#[must_use]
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
#[must_use]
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
#[must_use]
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
#[must_use]
pub fn code(body: &str, t: &Theme) -> El {
    text(body)
        .font(t.mono)
        .color(t.text)
        .wrap_anywhere()
        .w_full()
        .selectable(true)
        .selection_color(t.k.selection())
}
