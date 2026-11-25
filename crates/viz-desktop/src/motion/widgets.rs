//! Interactive motion primitives: reflow, fold, morph, rolling counters,
//! shared elements, and drag reorder.

use rune::{Color, El, GrowthSpec, Icon, TextStyle, Transition, Tx, icon, row};
use rune_kit::{Kit, RollingText};

use super::{
    presence::fade,
    tokens::{
        FOLD_FEATHER, GLIDE, MORPH_SCALE, PRESS_SCALE, QUICK, QUICK_PAIR, REFLOW, REFLOW_PAIR,
        SETTLE, SNAP,
    },
};
use crate::theme::{S6, Theme};

/// Applies viz's standard tactile press scale (`0.97`, auto-disabled under
/// Reduce Motion).
pub fn pressable(target: El) -> El {
    target.press_scale(PRESS_SCALE)
}

/// Attaches zero-bounce FLIP layout reflow motion to a keyed list row.
pub fn reflow(target: El) -> El {
    target.motion(REFLOW)
}

/// Configures a list container so exiting rows dissolve cleanly while siblings
/// close the gap.
pub fn reflow_container(target: El) -> El {
    target.motion(REFLOW).child_exit(fade(REFLOW_PAIR))
}

/// Configures a parent column to host smoothly folding disclosure bodies.
///
/// Every sibling inside a `fold_container` must carry an explicit `.key(...)`
/// so inserting or removing a conditional fold body does not shift positional
/// identity and ghost neighbouring siblings.
pub fn fold_container(target: El) -> El {
    target.growth(GrowthSpec::default())
}

/// Configures a collapsible body for velocity-preserving feathered height
/// gliding.
pub fn fold_row(target: El) -> El {
    target.fold_glide(SETTLE).fold_feather(FOLD_FEATHER)
}

/// Pins a disclosure's header key under the pointer across its open/close
/// commit.
pub fn toggle_anchored(header_key: impl Into<String>, tx: &mut Tx) {
    tx.keep_on_screen(header_key);
}

/// Rotating disclosure chevron that opts back into animation inside
/// `instant_changes` subtrees.
pub fn chevron(glyph: &'static Icon, size: f32, open: bool, open_radians: f32) -> El {
    icon(glyph, size)
        .animated_changes()
        .icon_rotation(if open { open_radians } else { 0.0 })
}

/// Fixed-box in-place icon swap using additive dissolve (no midpoint alpha dip)
/// and crisp scale morphing (Send <-> Stop, Copy <-> Check, running <-> done).
pub fn icon_morph(
    slot_key: impl Into<String>,
    state_key: impl Into<String>,
    glyph: &'static Icon,
    icon_size: f32,
    box_size: f32,
    color: Color,
) -> El {
    let morph = Transition::scale(MORPH_SCALE)
        .allow_small_scale()
        .combined(Transition::opacity())
        .springs(QUICK_PAIR);
    row()
        .key(slot_key)
        .size(box_size, box_size)
        .center()
        .dissolve()
        .child_exit(morph)
        .a11y_hidden()
        .child(
            icon(glyph, icon_size)
                .key(state_key)
                .color(color)
                .transition(morph),
        )
}

/// Zero-bounce rolling numeric label built on `rune_kit::RollingText`.
///
/// Pass `trailing = true` for right-aligned counters (`+42`, `10s`) so adding
/// a digit widens to the left without shifting surviving columns.
pub fn rolling_count(
    key: impl Into<String>,
    label: impl Into<String>,
    value: f64,
    font: TextStyle,
    color: Color,
    trailing: bool,
    k: &Kit,
) -> El {
    let mut rolling = RollingText::new(key, label)
        .font(font)
        .color(color)
        .spring(SNAP)
        .value(value);
    if trailing {
        rolling = rolling.trailing();
    }
    rolling.build(k)
}

/// Right-aligned `+added -removed` rolling diff stat pair in tabular monospace.
pub fn rolling_diff_stat(key_prefix: &str, added: u32, removed: u32, t: &Theme) -> El {
    row()
        .key(format!("{key_prefix}-stat"))
        .gap(S6)
        .center_y()
        .child(rolling_count(
            format!("{key_prefix}-add"),
            format!("+{added}"),
            f64::from(added),
            t.mono_small,
            t.success,
            true,
            &t.k,
        ))
        .child(rolling_count(
            format!("{key_prefix}-del"),
            format!("-{removed}"),
            f64::from(removed),
            t.mono_small,
            t.danger,
            true,
            &t.k,
        ))
}

/// Shared-element glide for compact indicators (provider rail pill, segmented
/// tab thumb).
pub fn shared_pill(id: impl Into<String>, target: El) -> El {
    target.matched(id).motion(QUICK)
}

/// Shared-element surface flight that crops instead of stretching text as
/// aspect changes.
pub fn shared_surface(id: impl Into<String>, target: El) -> El {
    target.matched(id).matched_crop().motion(GLIDE)
}

/// Launches an element from `source` to `dest` across container clips (e.g.
/// composer -> timeline).
pub fn launch_from(tx: &mut Tx, source: impl Into<String>, dest: impl Into<String>) {
    tx.unclipped_flights();
    tx.launch(source, dest);
}
