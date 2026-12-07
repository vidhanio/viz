//! Inline entity pill inks shared by composer pills and timeline links, so a
//! thread, task, model, skill, project, or file reads the same in both.

use rune::Color;

use crate::theme::Theme;

/// What an inline pill points at, for picking its [`EntityInk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    /// A thread (`&` mention, `viz://thread`).
    Thread,
    /// A delegated task or a model (`viz://task`, `^` model).
    Delegated,
    /// A registered project.
    Project,
    /// A skill (`$` skill).
    Skill,
    /// Files, attachments, entries, and everything else.
    Neutral,
}

/// Foreground, resting tint, hover tint, and hover foreground of one pill kind.
#[derive(Debug, Clone, Copy)]
pub struct EntityInk {
    /// Label and glyph ink.
    pub fg: Color,
    /// Background at rest.
    pub rest: Color,
    /// Background under the pointer.
    pub hover: Color,
    /// Label ink under the pointer.
    pub hover_fg: Color,
}

impl EntityInk {
    /// The neutral ink for files, attachments, and untyped targets.
    #[must_use]
    pub fn neutral(theme: &Theme) -> Self {
        let dark = theme.kit.dark;
        Self {
            fg: theme.text_strong,
            rest: theme.text.alpha(if dark { 0.08 } else { 0.06 }),
            hover: theme.text.alpha(if dark { 0.14 } else { 0.11 }),
            hover_fg: theme.accent_text,
        }
    }
}

/// Every pill ink resolved from a [`Theme`]; `Copy` so `'static` style
/// closures can capture it without holding the theme.
#[derive(Debug, Clone, Copy)]
pub struct EntityPalette {
    thread: EntityInk,
    delegated: EntityInk,
    project: EntityInk,
    skill: EntityInk,
    neutral: EntityInk,
}

impl EntityPalette {
    /// Resolves pill inks from `theme`.
    #[must_use]
    pub fn from_theme(theme: &Theme) -> Self {
        let dark = theme.kit.dark;
        let tinted = |fg: Color, base: Color| EntityInk {
            fg,
            rest: base.alpha(if dark { 0.15 } else { 0.11 }),
            hover: base.alpha(if dark { 0.24 } else { 0.19 }),
            hover_fg: fg,
        };
        Self {
            thread: tinted(theme.accent_text, theme.accent),
            delegated: tinted(theme.delegated, theme.delegated),
            project: tinted(theme.info, theme.info),
            skill: tinted(theme.steer, theme.steer),
            neutral: EntityInk::neutral(theme),
        }
    }

    /// The ink for `kind`.
    #[must_use]
    pub const fn ink(&self, kind: EntityKind) -> EntityInk {
        match kind {
            EntityKind::Thread => self.thread,
            EntityKind::Delegated => self.delegated,
            EntityKind::Project => self.project,
            EntityKind::Skill => self.skill,
            EntityKind::Neutral => self.neutral,
        }
    }
}
