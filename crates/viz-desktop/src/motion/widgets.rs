//! Interactive motion primitives: fold, rolling counters, and shared
//! elements.

use rune::{El, GrowthSpec, Icon, TextStyle, Tx, icon, row};
use rune_kit_core::{Kit, RollingText};

use super::tokens::{FOLD_FEATHER, QUICK, REFLOW, SETTLE, SNAP};
use crate::theme::{S6, Theme};

/// Configures a parent column to host smoothly folding disclosure bodies.
///
/// Every sibling inside a `fold_container` must carry an explicit `.key(...)`
/// so inserting or removing a conditional fold body does not shift positional
/// identity and ghost neighboring siblings.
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

/// Which edge of a [`RollingCount`] stays anchored when its label gains a
/// digit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RollingAlign {
    /// Grow from the left edge.
    #[default]
    Leading,
    /// Keep surviving digits in place, widening to the left (`+42`, `10s`).
    Trailing,
}

/// Zero-bounce rolling numeric label built on [`rune_kit_core::RollingText`].
pub struct RollingCount {
    key: String,
    label: String,
    value: f64,
    font: TextStyle,
    color: rune::Color,
    align: RollingAlign,
}

impl RollingCount {
    /// Starts a counter keyed `key` whose label animates to `value`.
    pub fn new(
        key: impl Into<String>,
        label: impl Into<String>,
        value: f64,
        font: TextStyle,
        color: rune::Color,
    ) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            value,
            font,
            color,
            align: RollingAlign::default(),
        }
    }

    /// Sets the anchored edge.
    pub const fn align(mut self, align: RollingAlign) -> Self {
        self.align = align;
        self
    }

    /// Builds the label against `kit`.
    pub fn build(self, kit: &Kit) -> El {
        let mut rolling = RollingText::new(self.key, self.label)
            .font(self.font)
            .color(self.color)
            .spring(SNAP)
            .value(self.value);
        if self.align == RollingAlign::Trailing {
            rolling = rolling.trailing();
        }
        rolling.build(kit)
    }
}

/// Right-aligned `+added -removed` rolling diff stat pair in tabular monospace.
#[must_use]
pub fn rolling_diff_stat(key_prefix: &str, added: u32, removed: u32, theme: &Theme) -> El {
    row()
        .key(format!("{key_prefix}-stat"))
        .gap(S6)
        .center_y()
        .child(
            RollingCount::new(
                format!("{key_prefix}-add"),
                format!("+{added}"),
                f64::from(added),
                theme.mono_small,
                theme.success,
            )
            .align(RollingAlign::Trailing)
            .build(&theme.kit),
        )
        .child(
            RollingCount::new(
                format!("{key_prefix}-del"),
                format!("-{removed}"),
                f64::from(removed),
                theme.mono_small,
                theme.danger,
            )
            .align(RollingAlign::Trailing)
            .build(&theme.kit),
        )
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
