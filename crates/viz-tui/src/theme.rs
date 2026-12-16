use ratatui::style::{Color, Modifier, Style};
use viz_client::theme::{Appearance, Rgba, Roles, Scheme, ThemeConfig};
#[derive(Debug, Clone)]
pub struct Theme {
    pub roles: Roles<Color>,
}
impl Theme {
    #[must_use]
    pub fn from_scheme(scheme: &Scheme, appearance: Appearance) -> Self {
        let derived = Roles::derive(scheme);
        let canvas = derived.canvas;
        let _ = appearance;
        Self {
            roles: derived.map(&|color| to_color(color.flatten(canvas))),
        }
    }

    pub fn from_config(config: &ThemeConfig, appearance: Appearance) -> Result<Self, String> {
        Ok(Self::from_scheme(&config.scheme(appearance)?, appearance))
    }

    #[must_use]
    pub fn default_for(appearance: Appearance) -> Self {
        Self::from_scheme(&Scheme::default_for(appearance), appearance)
    }

    #[must_use]
    pub fn fg(&self, color: Color) -> Style {
        let _ = self;
        Style::default().fg(color)
    }

    #[must_use]
    pub fn bold(&self, color: Color) -> Style {
        self.fg(color).add_modifier(Modifier::BOLD)
    }

    #[must_use]
    pub fn italic(&self, color: Color) -> Style {
        self.fg(color).add_modifier(Modifier::ITALIC)
    }

    #[must_use]
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only RGB canvas colors are produced by theme flattening"
    )]
    pub const fn canvas_rgb(&self) -> (u8, u8, u8) {
        match self.roles.canvas {
            Color::Rgb(red, green, blue) => (red, green, blue),
            _ => (0, 0, 0),
        }
    }
}
fn to_color(color: Rgba) -> Color {
    let [red, green, blue] = color.to_srgb8();
    Color::Rgb(red, green, blue)
}
