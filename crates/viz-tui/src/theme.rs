//! Styles. Text colors are the terminal's sixteen palette colors, so the TUI
//! follows the user's terminal theme in light and dark mode. Block
//! backgrounds, as pi tints tool calls and prompts, are blended from the
//! terminal's own background where it reports one and renders true color;
//! elsewhere blocks keep the default background.

use std::{sync::OnceLock, time::Duration};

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

/// Backgrounds of tinted blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blocks {
    /// A prompt the user sent.
    pub user: Color,
    /// A tool call still under way.
    pub pending: Color,
    pub success: Color,
    pub error: Color,
}

static BLOCKS: OnceLock<Option<Blocks>> = OnceLock::new();

/// Asks the terminal for its background, once, before it enters raw mode.
pub fn detect() {
    BLOCKS.get_or_init(|| {
        let truecolor = std::env::var("COLORTERM")
            .is_ok_and(|value| matches!(value.as_str(), "truecolor" | "24bit"));
        if !truecolor {
            return None;
        }
        let mut options = terminal_colorsaurus::QueryOptions::default();
        options.timeout = Duration::from_millis(200);
        let background = terminal_colorsaurus::background_color(options)
            .inspect_err(|error| {
                tracing::debug!(
                    error = error as &dyn std::error::Error,
                    "couldn't read the terminal background"
                );
            })
            .ok()?;
        Some(blocks(background.scale_to_8bit()))
    });
}

/// The block backgrounds, if [`detect`] found the terminal's.
pub fn tinted() -> Option<Blocks> {
    BLOCKS.get().copied().flatten()
}

/// Tints blended from `background`: lifted toward white on a dark terminal,
/// toward black on a light one, and toward green or red for a tool's outcome.
fn blocks(background: Rgb) -> Blocks {
    let (r, g, b) = background;
    let dark = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114 < 128_000;
    let neutral = if dark { (255, 255, 255) } else { (0, 0, 0) };
    let (lift, hue) = if dark { (0.07, 0.14) } else { (0.06, 0.12) };
    let rgb = |(r, g, b): Rgb| Color::Rgb(r, g, b);
    Blocks {
        user: rgb(mix(background, neutral, lift)),
        pending: rgb(mix(
            mix(background, neutral, lift / 2.0),
            (110, 130, 200),
            hue,
        )),
        success: rgb(mix(background, (80, 190, 110), hue)),
        error: rgb(mix(background, (220, 80, 80), hue)),
    }
}

type Rgb = (u8, u8, u8);

/// `from` moved `amount` of the way to `to`.
fn mix(from: Rgb, to: Rgb, amount: f32) -> Rgb {
    let channel = |a: u8, b: u8| {
        let mixed = (f32::from(b) - f32::from(a)).mul_add(amount, f32::from(a));
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to a channel's range first"
        )]
        let channel = mixed.round().clamp(0.0, 255.0) as u8;
        channel
    };
    (
        channel(from.0, to.0),
        channel(from.1, to.1),
        channel(from.2, to.2),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tints_lift_a_dark_background_and_sink_a_light_one() {
        let dark = blocks((20, 20, 20));
        let Color::Rgb(r, _, _) = dark.user else {
            panic!("expected true color");
        };
        assert!(r > 20);
        let Color::Rgb(_, g, _) = dark.success else {
            panic!("expected true color");
        };
        assert!(g > 20);
        let light = blocks((250, 250, 250));
        let Color::Rgb(r, _, _) = light.user else {
            panic!("expected true color");
        };
        assert!(r < 250);
    }
}
