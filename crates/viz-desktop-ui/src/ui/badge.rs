//! Semantic tones, diff statistics, and tooltip
//! helpers.

use rune::{Color, El, Icon, el, icon, row, text};

use crate::{
    motion,
    theme::{DOT, ICON, ICON_SMALL, RADIUS_XS, S4, S6, S24, Theme},
};

/// Semantic accent role for status cards, toasts, and inline status elements.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tone {
    /// Quiet neutral ink.
    #[default]
    Neutral,
    /// Destructive / error / removed status (`base08`).
    Danger,
    /// Attention / warning / approval status (`base0A`).
    Warning,
}

impl Tone {
    /// The status glyph cards and toasts lead with.
    #[must_use]
    pub const fn glyph(self) -> &'static Icon {
        match self {
            Self::Danger => &super::CIRCLE_ALERT,
            Self::Warning => &super::TRIANGLE_ALERT,
            Self::Neutral => &super::INFO,
        }
    }

    /// The tone's [`Tone::glyph`] in its ink, as a toast's leading mark.
    #[must_use]
    pub fn mark(self, t: &Theme) -> El {
        icon(self.glyph(), ICON).color(self.color(t))
    }

    /// Resolves foreground ink from `t`.
    #[must_use]
    pub const fn color(self, t: &Theme) -> Color {
        match self {
            Self::Neutral => t.muted,
            Self::Danger => t.danger,
            Self::Warning => t.warning,
        }
    }
}

/// Static tabular `+added -removed` diff stat pair (`mono_small`, `success` /
/// `danger`).
///
/// Keyed, along with each half, so a stat that appears beside other
/// unkeyed children, or a half that comes or goes, keeps its identity.
#[must_use]
pub fn diff_stat(added: u32, removed: u32, t: &Theme) -> El {
    let mut stat = row().key("diff-stat").gap(S6).center_y();
    if added == 0 && removed == 0 {
        return stat.child(text("+0").key("added").font(t.mono_small).color(t.faint));
    }
    if added > 0 {
        stat = stat.child(
            text(format!("+{added}"))
                .key("added")
                .font(t.mono_small)
                .color(t.success),
        );
    }
    if removed > 0 {
        stat = stat.child(
            text(format!("-{removed}"))
                .key("removed")
                .font(t.mono_small)
                .color(t.danger),
        );
    }
    stat
}

/// Rolling tabular `+added -removed` diff stat pair powered by
/// [`motion::rolling_diff_stat`].
#[must_use]
pub fn diff_stat_rolling(key_prefix: &str, added: u32, removed: u32, t: &Theme) -> El {
    motion::rolling_diff_stat(key_prefix, added, removed, t)
}

/// Formats tooltip copy with an optional trailing keyboard shortcut.
pub fn tooltip_text(label: &str, shortcut: Option<&str>) -> String {
    shortcut
        .filter(|s| !s.is_empty())
        .map_or_else(|| label.to_owned(), |key| format!("{label}  {key}"))
}

/// Attaches a consistent tooltip and accessibility shortcut hint to `target`.
#[must_use]
pub fn with_tooltip(target: El, label: &str, shortcut: Option<&str>) -> El {
    let tip = tooltip_text(label, shortcut);
    let mut out = target.help(tip);
    if let Some(key) = shortcut.filter(|s| !s.is_empty()) {
        out = out.shortcut_hint(key);
    }
    out
}

/// A compact fixed-size dot indicator (`DOT × DOT`).
#[must_use]
pub fn dot(color: Color) -> El {
    el().size(DOT, DOT)
        .radius(DOT / 2.0)
        .fill(color)
        .a11y_hidden()
}

/// Background tint of an "on" [`toggle_chip`] (and anything that mirrors one).
#[must_use]
pub fn toggle_tint(tint: Color, t: &Theme) -> Color {
    tint.alpha(if t.k.dark { 0.22 } else { 0.14 })
}

/// Flat pressable on/off chip: `tint`-washed with `tint` ink when `on`, muted
/// and transparent otherwise. Callers attach the press handler and a11y.
pub fn toggle_chip(
    key: impl Into<String>,
    glyph: Option<&'static Icon>,
    label: &str,
    on: bool,
    tint: Color,
    t: &Theme,
) -> El {
    let ink = if on { tint } else { t.muted };
    let mut chip = row()
        .key(key)
        .role("button")
        .h(S24)
        .px(S6)
        .gap(S4)
        .center_y()
        .radius(RADIUS_XS)
        .preserve_focus_on_press(true)
        .children(glyph.map(|glyph| icon(glyph, ICON_SMALL).color(ink).a11y_hidden()))
        .child(text(label).font(t.small_medium).color(ink).a11y_hidden());
    chip = if on {
        chip.fill(toggle_tint(tint, t))
    } else {
        chip.hover(t.hover_wash).press(t.pressed_wash)
    };
    chip
}
