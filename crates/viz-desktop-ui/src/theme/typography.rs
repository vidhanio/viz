//! Typography scale and syntax highlighting theme derivation for [`Theme`].

use rune::{Color, TextStyle};
use rune_kit::{
    Kit,
    syntax::{Syntax, SyntaxTheme},
};

use super::{palette::legible, scheme::Scheme};

/// Complete 14-slot typography scale.
pub(super) struct Typography {
    pub(super) hero: TextStyle,
    pub(super) hero_narrow: TextStyle,
    pub(super) title: TextStyle,
    pub(super) body: TextStyle,
    pub(super) ui: TextStyle,
    pub(super) ui_medium: TextStyle,
    pub(super) panel_row: TextStyle,
    pub(super) small: TextStyle,
    pub(super) small_medium: TextStyle,
    pub(super) micro: TextStyle,
    pub(super) micro_medium: TextStyle,
    pub(super) mono: TextStyle,
    pub(super) mono_small: TextStyle,
    pub(super) mono_micro: TextStyle,
}

/// Theme inks that syntax highlighting has to stay legible against.
pub(super) struct SyntaxInks {
    pub(super) text: Color,
    pub(super) muted: Color,
    pub(super) faint: Color,
    pub(super) success: Color,
    pub(super) danger: Color,
}

impl Typography {
    /// Builds the syntax highlighting palette from `scheme`'s accents,
    /// verifying `>= 4.5:1` contrast against code surfaces and diff word-change
    /// washes.
    pub(super) fn syntax(
        kit: &Kit,
        scheme: &Scheme,
        surfaces: &[Color],
        dark: bool,
        inks: &SyntaxInks,
    ) -> SyntaxTheme {
        let base = scheme.base;
        let code = |ink: Color| legible(ink, surfaces, dark, 4.5);
        let blue = code(base[0xD]);
        let orange = code(base[0x9]);
        let neutral = code(inks.text);
        let punctuation = code(inks.muted);
        [
            (Syntax::Keyword, code(base[0xE])),
            (Syntax::String, code(base[0xB])),
            (Syntax::Number, orange),
            (Syntax::Comment, code(inks.faint)),
            (Syntax::Type, code(base[0xA])),
            (Syntax::Function, blue),
            (Syntax::Property, code(base[0x8])),
            (Syntax::Punctuation, punctuation),
            (Syntax::Inserted, code(inks.success)),
            (Syntax::Deleted, code(inks.danger)),
            (Syntax::Parameter, neutral),
            (Syntax::Heading, blue),
            (Syntax::Link, blue),
            (Syntax::Operator, punctuation),
            (Syntax::Regex, code(base[0xC])),
            (Syntax::Attribute, orange),
            (Syntax::Variable, neutral),
        ]
        .into_iter()
        .fold(SyntaxTheme::from_kit(kit), |theme, (kind, color)| {
            theme.with(kind, color)
        })
    }

    /// Populates `kit.ty` and returns all [`Typography`] slots.
    pub(super) fn new(kit: &mut Kit) -> Self {
        let medium = |style: TextStyle| TextStyle {
            weight: 520.0,
            ..style
        };
        let ui = TextStyle::new(14.0, 400.0).lh(20.0);
        let small = TextStyle::new(12.0, 400.0).lh(16.0);
        let micro = TextStyle::new(11.0, 400.0).lh(15.0);
        let body = TextStyle::new(14.0, 400.0).lh(22.75);
        let mono = TextStyle::new(12.0, 400.0)
            .mono()
            .lh(18.0)
            .features("'tnum' 1");
        let mono_small = TextStyle::new(11.0, 400.0)
            .mono()
            .lh(16.0)
            .features("'tnum' 1");
        let mono_micro = TextStyle::new(10.0, 450.0)
            .mono()
            .lh(14.0)
            .features("'tnum' 1");

        let ui_medium = medium(ui);
        let small_medium = medium(small);
        let micro_medium = TextStyle {
            weight: 500.0,
            ..micro
        };
        kit.ty.ui = ui;
        kit.ty.ui_medium = ui_medium;
        kit.ty.ui_compact = ui.lh(small.line_height);
        kit.ty.small = small;
        kit.ty.small_medium = small_medium;
        kit.ty.body = body;
        kit.ty.body_medium = medium(body);
        kit.ty.mono = mono;

        Self {
            hero: TextStyle::new(30.0, 400.0).lh(36.0).tracking(-0.75),
            hero_narrow: TextStyle::new(24.0, 400.0).lh(32.0).tracking(-0.60),
            title: TextStyle::new(14.0, 600.0).lh(20.0).tracking(-0.18),
            body,
            ui,
            ui_medium,
            panel_row: TextStyle::new(13.0, 500.0).lh(18.0),
            small,
            small_medium,
            micro,
            micro_medium,
            mono,
            mono_small,
            mono_micro,
        }
    }
}
