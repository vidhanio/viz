//! Deterministic project colour hashing and squircle monograms.

use rune::{Color, El, TextStyle, icon, row, text};
use viz_protocol::Project;

use super::icons::MESSAGE_SQUARE_DASHED;
use crate::theme::{Theme, squircle_radius};

/// Stable hash mapping a project name onto one of the nine `project_palette`
/// slots (`(h * 31 + cp) % 9`).
fn project_color_index(name: &str) -> usize {
    name.chars().fold(0usize, |acc, ch| {
        acc.wrapping_mul(31).wrapping_add(ch as usize)
    }) % 9
}

/// A project's accent colour, derived from its name.
fn project_color(name: &str, theme: &Theme) -> Color {
    theme.project_palette[project_color_index(name)]
}

/// Extracts one or two lowercase monogram initials from a project name.
fn project_initials(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|character: char| {
            character.is_whitespace() || matches!(character, '-' | '_' | '/' | '.')
        })
        .filter(|part| !part.is_empty())
        .collect();
    match words.as_slice() {
        [] => "p".to_owned(),
        [only] => only.chars().take(2).flat_map(char::to_lowercase).collect(),
        [first, second, ..] => first
            .chars()
            .take(1)
            .chain(second.chars().take(1))
            .flat_map(char::to_lowercase)
            .collect(),
    }
}

/// Renders a flat `size × size` squircle monogram (`25%` radius, `14%` colour
/// tint and contrast-verified lowercase sans-serif initials).
fn project_monogram(name: &str, size: f32, theme: &Theme) -> El {
    let color = project_color(name, theme);
    let initials = project_initials(name);
    let font_size = (size * 0.56).clamp(9.5, 18.0);
    let font = TextStyle {
        size: font_size,
        weight: 600.0,
        line_height: font_size,
        ..theme.small
    };
    row()
        .size(size, size)
        .center()
        .radius(squircle_radius(size))
        .fill(color.alpha(0.14))
        .a11y_hidden()
        .child(text(initials).font(font).color(color))
}

/// Neutral squircle mark used for threads and drafts without an assigned
/// project.
fn no_project_mark(size: f32, theme: &Theme) -> El {
    let glyph_size = (size * 0.62).clamp(10.0, 18.0);
    row()
        .size(size, size)
        .center()
        .radius(squircle_radius(size))
        .fill(theme.chip_fill)
        .a11y_hidden()
        .child(icon(&MESSAGE_SQUARE_DASHED, glyph_size).color(theme.muted))
}

/// Renders a project's `size × size` squircle monogram, or [`no_project_mark`]
/// when `project` is `None`.
#[must_use]
pub fn project_mark(project: Option<&Project>, size: f32, theme: &Theme) -> El {
    project.map_or_else(
        || no_project_mark(size, theme),
        |project| project_monogram(&project.name, size, theme),
    )
}
