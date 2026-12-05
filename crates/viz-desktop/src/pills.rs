//! How the desktop draws a [`Pill`]: its icon and ink, shared by composer
//! pills and the links in rendered messages so a reference looks the same
//! while it is typed and after it is sent.

use rune::{Icon, LinkPaint, PillStyle, Span};
use viz_client::pill::Pill;

use crate::ui::{self, EntityKind, EntityPalette};

/// The ink category and icon of `pill`.
pub fn look(pill: &Pill) -> (EntityKind, &'static Icon) {
    match pill {
        Pill::File { path } => (EntityKind::Neutral, ui::file_icon(path)),
        Pill::Directory => (EntityKind::Neutral, &ui::FOLDER),
        Pill::Attachment { name } => (
            EntityKind::Neutral,
            name.as_deref().map_or(&ui::PAPERCLIP, ui::file_icon),
        ),
        Pill::Thread => (EntityKind::Thread, &ui::THREAD),
        Pill::Task => (EntityKind::Delegated, &ui::BOT),
        Pill::Model { harness } => (
            EntityKind::Delegated,
            harness.as_deref().map_or(&ui::CPU, ui::harness_icon),
        ),
        Pill::Skill => (EntityKind::Skill, &ui::SPARKLES),
        Pill::Environment => (EntityKind::Neutral, &ui::SERVER),
        Pill::Project => (EntityKind::Project, &ui::FOLDER_GIT2),
        Pill::Link => (EntityKind::Neutral, &ui::GLOBE),
        Pill::Item => (EntityKind::Neutral, &ui::LINK),
    }
}

/// A composer pill: the editor text carries the sigil, the style the icon.
pub fn editor_style(pill: &Pill, palette: &EntityPalette) -> PillStyle {
    let (kind, icon) = look(pill);
    let ink = palette.ink(kind);
    PillStyle::default().bg(ink.rest).fg(ink.fg).icon(icon)
}

/// A link in rendered Markdown that is a pill, resting and under the pointer.
pub fn link_style(pill: &Pill, palette: &EntityPalette) -> (Span, LinkPaint) {
    let (kind, _) = look(pill);
    let ink = palette.ink(kind);
    let span = Span::new(0, 0)
        .color(ink.fg)
        .weight(500.0)
        .bg(ink.rest, 3.0);
    (span, LinkPaint::new().color(ink.hover_fg).bg(ink.hover))
}
