//! Thread settings flags shared by `thread launch`, `thread set`, and
//! `agent spawn`.
use std::fmt;

use clap::{Args, ValueEnum};
use viz_protocol::{AccessMode, ThreadSettings};

/// Flags that set fields of a thread's [`ThreadSettings`].
#[derive(Debug, Args)]
pub struct SettingsArgs {
    /// Model identifier.
    #[arg(long)]
    model: Option<String>,
    /// Thinking level, selected as the harness's thought-level option.
    #[arg(long, value_name = "LEVEL")]
    thinking: Option<String>,
    /// What the harness may do.
    #[arg(long, value_enum)]
    access: Option<Access>,
}

impl SettingsArgs {
    /// `settings` with every given flag applied.
    pub fn apply(self, settings: ThreadSettings) -> ThreadSettings {
        ThreadSettings {
            model: self.model.or(settings.model),
            thinking: self.thinking.or(settings.thinking),
            access: self.access.map(AccessMode::from).or(settings.access),
            options: settings.options,
        }
    }

    /// Whether no flag was given.
    pub const fn is_empty(&self) -> bool {
        self.model.is_none() && self.thinking.is_none() && self.access.is_none()
    }
}

/// The CLI spelling of an [`AccessMode`].
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Access {
    /// Select the harness's full-access mode and allow every request.
    Full,
    /// Select the harness's read-only mode and reject anything but reads.
    ReadOnly,
}

impl From<Access> for AccessMode {
    fn from(access: Access) -> Self {
        match access {
            Access::Full => Self::FullAccess,
            Access::ReadOnly => Self::ReadOnly,
        }
    }
}

impl From<AccessMode> for Access {
    fn from(access: AccessMode) -> Self {
        match access {
            AccessMode::FullAccess => Self::Full,
            AccessMode::ReadOnly => Self::ReadOnly,
        }
    }
}

impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.to_possible_value().ok_or(fmt::Error)?;
        f.write_str(value.get_name())
    }
}
