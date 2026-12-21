//! Full `[client]` application configuration.

use std::path::Path;

use serde::Deserialize;
use viz_config::Component;

use crate::theme::ThemeConfig;

/// The shared `[client]` table: connection selection plus client presentation
/// configuration.
///
/// `viz_client::ClientConfig` projects only the connection keys so the CLI and
/// peers stay free of UI dependencies; this type parses and validates the full
/// table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppConfig {
    /// Selected configured environment (`None` connects to this machine).
    pub environment: Option<String>,
    /// Base16 schemes used by the desktop and terminal clients.
    pub theme: ThemeConfig,
}

impl AppConfig {
    /// Loads the full `[client]` table, defaulting when absent.
    ///
    /// # Errors
    /// Returns configuration read or parse errors.
    pub fn load(config: Option<&Path>) -> Result<Self, viz_config::Error> {
        Component::Client.load(config)
    }
}
