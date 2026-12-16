//! Official brand marks for harnesses and subscription providers.
//!
//! Vendored as normalized SVGs under `assets/brands/` (see `SOURCES.md`
//! there). Frontends render the same bytes through Rune `Icon::svg` or a
//! terminal image protocol; unknown identifiers return `None` so callers can
//! fall back to a generic glyph.

pub use crate::theme::Appearance as Theme;

/// One vendored brand mark.
///
/// Variants are keyed by the mark, not by the harness or provider that displays
/// it, so shared marks (for example Claude for both the harness and the
/// subscription provider) have a single variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Brand {
    /// Google Antigravity (`agy` harness, Antigravity provider).
    Antigravity,
    /// Anthropic Claude (`claude` harness, Claude provider).
    Claude,
    /// `DeepSeek Harness` (`dsh` harness).
    DeepSeek,
    /// Oh My Pi (`omp` harness).
    OhMyPi,
    /// `OpenAI` (`codex` harness, provider).
    OpenAi,
    /// `OpenCode` (harness and provider).
    OpenCode,
    /// Pi (`pi` harness).
    Pi,
}

impl Brand {
    /// Every vendored mark, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::Antigravity,
        Self::Claude,
        Self::DeepSeek,
        Self::OhMyPi,
        Self::OpenAi,
        Self::OpenCode,
        Self::Pi,
    ];

    /// Maps a harness identifier or alias to its brand mark.
    #[must_use]
    pub fn for_harness(harness: &str) -> Option<Self> {
        match harness {
            "agy" | "antigravity" => Some(Self::Antigravity),
            "claude" | "anthropic" => Some(Self::Claude),
            "codex" | "openai" => Some(Self::OpenAi),
            "dsh" | "deepseek" => Some(Self::DeepSeek),
            "omp" | "oh-my-pi" => Some(Self::OhMyPi),
            "opencode" => Some(Self::OpenCode),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }

    /// Maps a subscription provider identifier or alias to its brand mark.
    #[must_use]
    pub fn for_provider(provider: &str) -> Option<Self> {
        match provider {
            "claude" | "anthropic" => Some(Self::Claude),
            "openai" | "codex" => Some(Self::OpenAi),
            "opencode" => Some(Self::OpenCode),
            "antigravity" | "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }

    /// The normalized SVG bytes for the mark on the given theme appearance.
    ///
    /// Full-color marks use one file for both themes; `OpenAI` and `OpenCode`
    /// have official light/dark variants.
    #[must_use]
    pub const fn svg(self, theme: Theme) -> &'static [u8] {
        match (self, theme) {
            (Self::Antigravity, _) => include_bytes!("../assets/brands/antigravity.svg"),
            (Self::Claude, _) => include_bytes!("../assets/brands/claude.svg"),
            (Self::DeepSeek, _) => include_bytes!("../assets/brands/deepseek-harness.svg"),
            (Self::OhMyPi, _) => include_bytes!("../assets/brands/oh-my-pi.svg"),
            (Self::OpenAi, Theme::Light) => include_bytes!("../assets/brands/openai-light.svg"),
            (Self::OpenAi, Theme::Dark) => include_bytes!("../assets/brands/openai-dark.svg"),
            (Self::OpenCode, Theme::Light) => include_bytes!("../assets/brands/opencode-light.svg"),
            (Self::OpenCode, Theme::Dark) => include_bytes!("../assets/brands/opencode-dark.svg"),
            (Self::Pi, _) => include_bytes!("../assets/brands/pi.svg"),
        }
    }
}
