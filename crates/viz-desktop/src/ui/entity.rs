//! Inline entity pill inks shared by composer pills and timeline `viz://`
//! links, so a thread, task, model, project, or file reads the same in both.

use rune::Color;

use super::Tone;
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
    pub fn neutral(t: &Theme) -> Self {
        let dark = t.k.dark;
        Self {
            fg: t.text_strong,
            rest: t.text.alpha(if dark { 0.08 } else { 0.06 }),
            hover: t.text.alpha(if dark { 0.14 } else { 0.11 }),
            hover_fg: t.accent_text,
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
    neutral: EntityInk,
    /// Plain pill label ink (skills and unknown targets tint only this).
    pub text: Color,
    /// Secondary label ink for unresolved targets.
    pub text_secondary: Color,
    /// Skill pill ink.
    pub steer: Color,
    tones: [Color; 5],
}

impl EntityPalette {
    /// Resolves pill inks from `t`.
    pub fn from_theme(t: &Theme) -> Self {
        let dark = t.k.dark;
        let tinted = |fg: Color, base: Color| EntityInk {
            fg,
            rest: base.alpha(if dark { 0.15 } else { 0.11 }),
            hover: base.alpha(if dark { 0.24 } else { 0.19 }),
            hover_fg: fg,
        };
        Self {
            thread: tinted(t.accent_text, t.accent),
            delegated: tinted(t.delegated, t.delegated),
            project: tinted(t.info, t.info),
            neutral: EntityInk::neutral(t),
            text: t.text,
            text_secondary: t.text_secondary,
            steer: t.steer,
            tones: [
                Tone::Neutral.color(t),
                Tone::Success.color(t),
                Tone::Danger.color(t),
                Tone::Warning.color(t),
                Tone::Merged.color(t),
            ],
        }
    }

    /// The ink for `kind`.
    pub const fn ink(&self, kind: EntityKind) -> EntityInk {
        match kind {
            EntityKind::Thread => self.thread,
            EntityKind::Delegated => self.delegated,
            EntityKind::Project => self.project,
            EntityKind::Neutral => self.neutral,
        }
    }

    /// A [`Tone`]'s ink, for status-tinted pills such as GitHub items.
    pub const fn tone(&self, tone: Tone) -> Color {
        self.tones[match tone {
            Tone::Neutral => 0,
            Tone::Success => 1,
            Tone::Danger => 2,
            Tone::Warning => 3,
            Tone::Merged => 4,
        }]
    }
}
