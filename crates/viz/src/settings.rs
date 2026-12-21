//! Thread settings flags shared by `thread launch`, `thread set`, and
//! `agent spawn`.
use clap::Args;
use viz_protocol::ThreadSettings;

/// Flags that set fields of a thread's [`ThreadSettings`].
#[derive(Debug, Args)]
pub struct SettingsArgs {
    /// Model identifier.
    #[arg(long)]
    model: Option<String>,
    /// Thinking level, selected as the harness's thought-level option.
    #[arg(long, value_name = "LEVEL")]
    thinking: Option<String>,
}

impl SettingsArgs {
    /// `settings` with every given flag applied.
    pub fn apply(self, settings: ThreadSettings) -> ThreadSettings {
        ThreadSettings {
            model: self.model.or(settings.model),
            thinking: self.thinking.or(settings.thinking),
            options: settings.options,
        }
    }

    /// Whether no flag was given.
    pub const fn is_empty(&self) -> bool {
        self.model.is_none() && self.thinking.is_none()
    }
}
