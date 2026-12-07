//! Interactive motion primitives: fold, morph, rolling counters, and
//! shared elements.

use rune::{Color, El, GrowthSpec, Icon, TextStyle, Transition, Tx, icon, row};
use rune_kit::{Kit, RollingText};

use super::tokens::{FOLD_FEATHER, MORPH_SCALE, QUICK, QUICK_PAIR, REFLOW, SETTLE, SNAP};
use crate::theme::{S6, Theme};

/// Configures a parent column to host smoothly folding disclosure bodies.
///
/// Every sibling inside a `fold_container` must carry an explicit `.key(...)`
/// so inserting or removing a conditional fold body does not shift positional
/// identity and ghost neighbouring siblings.
#[must_use]
pub fn fold_container(target: El) -> El {
    target.growth(GrowthSpec::default())
}

/// Configures a collapsible body for velocity-preserving feathered height
/// gliding.
#[must_use]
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
#[must_use]
pub fn chevron(glyph: &'static Icon, size: f32, open: bool, open_radians: f32) -> El {
    icon(glyph, size)
        .animated_changes()
        .icon_rotation(if open { open_radians } else { 0.0 })
}

/// Fixed-box in-place icon swap using additive dissolve (no midpoint alpha dip)
/// and crisp scale morphing (Send <-> Stop, Copy <-> Check, running <-> done).
#[expect(
    clippy::too_many_arguments,
    reason = "public widget signature is shared with viz-desktop, which keeps the six semantic parameters"
)]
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
#[expect(
    clippy::too_many_arguments,
    reason = "public widget signature is shared with viz-desktop; the counter needs its key, label, value, type, ink, alignment, and kit"
)]
pub fn rolling_count(
    key: impl Into<String>,
    label: impl Into<String>,
    value: f64,
    font: TextStyle,
    color: Color,
    trailing: bool,
    kit: &Kit,
) -> El {
    let mut rolling = RollingText::new(key, label)
        .font(font)
        .color(color)
        .spring(SNAP)
        .value(value);
    if trailing {
        rolling = rolling.trailing();
    }
    rolling.build(kit)
}

/// Right-aligned `+added -removed` rolling diff stat pair in tabular monospace.
#[must_use]
pub fn rolling_diff_stat(key_prefix: &str, added: u32, removed: u32, theme: &Theme) -> El {
    row()
        .key(format!("{key_prefix}-stat"))
        .gap(S6)
        .center_y()
        .child(rolling_count(
            format!("{key_prefix}-add"),
            format!("+{added}"),
            f64::from(added),
            theme.mono_small,
            theme.success,
            true,
            &theme.k,
        ))
        .child(rolling_count(
            format!("{key_prefix}-del"),
            format!("-{removed}"),
            f64::from(removed),
            theme.mono_small,
            theme.danger,
            true,
            &theme.k,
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
    target.matched(id).matched_crop().motion(REFLOW)
}
