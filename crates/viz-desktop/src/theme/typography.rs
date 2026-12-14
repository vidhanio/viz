//! Typography scale and syntax highlighting for [`Theme`](super::Theme).

use rune::{Color, TextStyle};
use rune_kit_core::{
    Kit,
    syntax::{Syntax, SyntaxTheme},
};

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

impl Typography {
    /// Maps the scheme's syntax roles onto every token kind `rune-kit-core`
    /// highlights.
    pub(super) fn highlight(kit: &Kit, syntax: &viz_config::theme::Syntax<Color>) -> SyntaxTheme {
        [
            (Syntax::Keyword, syntax.keyword),
            (Syntax::String, syntax.string),
            (Syntax::Number, syntax.constant),
            (Syntax::Comment, syntax.comment),
            (Syntax::Type, syntax.type_name),
            (Syntax::Function, syntax.function),
            (Syntax::Property, syntax.property),
            (Syntax::Punctuation, syntax.punctuation),
            (Syntax::Inserted, syntax.inserted),
            (Syntax::Deleted, syntax.deleted),
            (Syntax::Parameter, syntax.plain),
            (Syntax::Heading, syntax.function),
            (Syntax::Link, syntax.function),
            (Syntax::Operator, syntax.punctuation),
            (Syntax::Regex, syntax.regex),
            (Syntax::Attribute, syntax.constant),
            (Syntax::Variable, syntax.plain),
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
