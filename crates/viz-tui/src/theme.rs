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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blocks {
    pub user: Color,
    pub pending: Color,
    pub success: Color,
    pub error: Color,
}

static BLOCKS: OnceLock<Option<Blocks>> = OnceLock::new();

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

pub fn tinted() -> Option<Blocks> {
    BLOCKS.get().copied().flatten()
}

fn blocks(background: Rgb) -> Blocks {
    let (red, green, blue) = background;
    let dark = u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114 < 128_000;
    let neutral = if dark { (255, 255, 255) } else { (0, 0, 0) };
    let (lift, hue) = if dark { (0.07, 0.14) } else { (0.06, 0.12) };
    let rgb = |(red, green, blue): Rgb| Color::Rgb(red, green, blue);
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

fn mix(from: Rgb, to: Rgb, amount: f32) -> Rgb {
    let channel = |start: u8, end: u8| {
        let mixed = (f32::from(end) - f32::from(start)).mul_add(amount, f32::from(start));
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
