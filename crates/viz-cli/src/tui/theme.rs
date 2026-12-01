//! Styles. Every color is one of the terminal's sixteen palette colors, so the
//! TUI follows the user's terminal theme in light and dark mode.

use ratatui::style::{Color, Modifier, Style};

pub const ACCENT: Color = Color::Cyan;

pub const fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

pub const fn accent() -> Style {
    Style::new().fg(ACCENT)
}

pub const fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

pub const fn error() -> Style {
    Style::new().fg(Color::Red)
}

pub const fn warning() -> Style {
    Style::new().fg(Color::Yellow)
}

pub const fn success() -> Style {
    Style::new().fg(Color::Green)
}

pub const fn added() -> Style {
    Style::new().fg(Color::Green)
}

pub const fn removed() -> Style {
    Style::new().fg(Color::Red)
}

pub fn thinking() -> Style {
    Style::new().add_modifier(Modifier::DIM | Modifier::ITALIC)
}

pub const fn code() -> Style {
    Style::new().fg(Color::Yellow)
}

pub const fn selected() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

pub const fn user() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// The editor rule's color for a thinking level, as pi tints its editor
/// border: higher effort reads warmer.
pub fn thinking_level(level: Option<&str>) -> Style {
    let color = match level.map(str::to_ascii_lowercase).as_deref() {
        None | Some("off" | "none") => Color::DarkGray,
        Some("minimal" | "low") => Color::Blue,
        Some("medium") => Color::Cyan,
        Some("high") => Color::Magenta,
        Some(_) => Color::LightMagenta,
    };
    Style::new().fg(color)
}
