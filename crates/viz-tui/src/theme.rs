//! The terminal's colors: the shared base16 roles (`viz_config::theme`),
//! each flattened over the scheme's canvas and reduced to the colors the
//! terminal can show. The scheme follows the terminal background's
//! appearance.

use std::{sync::OnceLock, time::Duration};

use ratatui::style::{Color, Modifier, Style};
use viz_config::theme::{Appearance, Rgba, Roles, Scheme, ThemeConfig};

/// The colors a terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// 24-bit color (`$COLORTERM` is `truecolor` or `24bit`).
    TrueColor,
    /// The xterm 256-color palette (`$TERM` names `256color`).
    Indexed,
    /// The sixteen ANSI colors.
    Ansi,
}

/// The sixteen ANSI colors at xterm's default values.
const ANSI: [(Color, [u8; 3]); 16] = [
    (Color::Black, [0, 0, 0]),
    (Color::Red, [205, 0, 0]),
    (Color::Green, [0, 205, 0]),
    (Color::Yellow, [205, 205, 0]),
    (Color::Blue, [0, 0, 238]),
    (Color::Magenta, [205, 0, 205]),
    (Color::Cyan, [0, 205, 205]),
    (Color::Gray, [229, 229, 229]),
    (Color::DarkGray, [127, 127, 127]),
    (Color::LightRed, [255, 0, 0]),
    (Color::LightGreen, [0, 255, 0]),
    (Color::LightYellow, [255, 255, 0]),
    (Color::LightBlue, [92, 92, 255]),
    (Color::LightMagenta, [255, 0, 255]),
    (Color::LightCyan, [0, 255, 255]),
    (Color::White, [255, 255, 255]),
];

impl Depth {
    fn detect() -> Self {
        let colorterm = std::env::var("COLORTERM").unwrap_or_default();
        let term = std::env::var("TERM").unwrap_or_default();
        if matches!(colorterm.as_str(), "truecolor" | "24bit") {
            Self::TrueColor
        } else if term.contains("256color") {
            Self::Indexed
        } else {
            Self::Ansi
        }
    }

    /// The nearest color this depth can show to opaque `color`, by Oklab
    /// distance.
    fn reduce(self, color: Rgba) -> Color {
        let [red, green, blue] = color.to_srgb8();
        match self {
            Self::TrueColor => Color::Rgb(red, green, blue),
            Self::Indexed => {
                const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let cube = (0..216u8).map(|index| {
                    let level = |digit: u8| CUBE[usize::from(digit % 6)];
                    (
                        16 + index,
                        [level(index / 36), level(index / 6), level(index)],
                    )
                });
                let grays = (0..24u8).map(|step| (232 + step, [8 + 10 * step; 3]));
                Color::Indexed(nearest(color, (16, [0; 3]), cube.chain(grays)))
            }
            Self::Ansi => nearest(color, ANSI[0], ANSI),
        }
    }
}

/// Whichever of `first` and `others` lies nearest `color` in Oklab.
fn nearest<T>(
    color: Rgba,
    first: (T, [u8; 3]),
    others: impl IntoIterator<Item = (T, [u8; 3])>,
) -> T {
    let [lightness, green_red, blue_yellow, _] = color.to_oklab();
    let distance = |srgb: [u8; 3]| {
        let [other_lightness, other_green_red, other_blue_yellow, _] =
            Rgba::from_srgb8(srgb).to_oklab();
        (lightness - other_lightness)
            .hypot(green_red - other_green_red)
            .hypot(blue_yellow - other_blue_yellow)
    };
    let start = (distance(first.1), first.0);
    others
        .into_iter()
        .fold(start, |best, (value, srgb)| {
            let candidate = distance(srgb);
            if candidate < best.0 {
                (candidate, value)
            } else {
                best
            }
        })
        .1
}

/// Washes behind blocks of the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blocks {
    pub user: Color,
    pub pending: Color,
    pub success: Color,
    pub error: Color,
}

/// The installed palette, and blocks when the terminal shows enough colors
/// for a wash to stay distinct from the canvas.
struct Palette {
    roles: Roles<Color>,
    blocks: Option<Blocks>,
}

static PALETTE: OnceLock<Palette> = OnceLock::new();

impl Palette {
    fn new(scheme: &Scheme, depth: Depth) -> Self {
        let roles = Roles::derive(scheme);
        let canvas = roles.canvas;
        let roles = roles.map(&|color: Rgba| depth.reduce(color.flatten(canvas)));
        let blocks = (depth == Depth::TrueColor).then_some(Blocks {
            user: roles.mine,
            pending: roles.selected,
            success: roles.added,
            error: roles.removed,
        });
        Self { roles, blocks }
    }
}

/// Picks the scheme for the terminal background's appearance (dark when the
/// terminal does not say) and the terminal's color depth, once.
///
/// # Errors
/// Returns a message when the configured scheme file cannot be loaded.
pub fn install(config: &ThemeConfig) -> Result<(), String> {
    let mut options = terminal_colorsaurus::QueryOptions::default();
    options.timeout = Duration::from_millis(200);
    let appearance = match terminal_colorsaurus::theme_mode(options) {
        Ok(terminal_colorsaurus::ThemeMode::Light) => Appearance::Light,
        Ok(terminal_colorsaurus::ThemeMode::Dark) => Appearance::Dark,
        Err(error) => {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "couldn't read the terminal background"
            );
            Appearance::Dark
        }
    };
    let scheme = config.scheme(appearance)?;
    _ = PALETTE.set(Palette::new(&scheme, Depth::detect()));
    Ok(())
}

fn palette() -> &'static Palette {
    PALETTE.get_or_init(|| Palette::new(&Scheme::default_for(Appearance::Dark), Depth::TrueColor))
}

fn roles() -> &'static Roles<Color> {
    &palette().roles
}

pub fn tinted() -> Option<Blocks> {
    palette().blocks
}

pub fn dim() -> Style {
    Style::new().fg(roles().muted)
}

pub fn accent() -> Style {
    Style::new().fg(roles().accent_text)
}

pub const fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

pub fn error() -> Style {
    Style::new().fg(roles().danger)
}

pub fn warning() -> Style {
    Style::new().fg(roles().warning)
}

pub fn success() -> Style {
    Style::new().fg(roles().success)
}

pub fn added() -> Style {
    Style::new().fg(roles().syntax.inserted)
}

pub fn removed() -> Style {
    Style::new().fg(roles().syntax.deleted)
}

pub fn thinking() -> Style {
    Style::new()
        .fg(roles().muted)
        .add_modifier(Modifier::ITALIC)
}

pub fn code() -> Style {
    Style::new().fg(roles().syntax.string)
}

pub fn selected() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

pub fn user() -> Style {
    Style::new()
        .fg(roles().text_strong)
        .add_modifier(Modifier::BOLD)
}

pub fn thinking_level(level: Option<&str>) -> Style {
    let roles = roles();
    let color = match level.map(str::to_ascii_lowercase).as_deref() {
        None | Some("off" | "none") => roles.faint,
        Some("minimal" | "low") => roles.accent_text,
        Some("medium") => roles.info,
        Some("high") => roles.delegated,
        Some(_) => roles.steer,
    };
    Style::new().fg(color)
}
