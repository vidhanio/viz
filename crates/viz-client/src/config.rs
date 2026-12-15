//! Complete `[client]` table configuration for viz clients.

use std::path::Path;

use serde::Deserialize;
use viz_config::{Endpoint, ResolveEndpointError};

use crate::theme::ThemeConfig;

/// The shared `[client]` table, combining connection settings from
/// `viz-config` with client presentation configuration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    /// Connection settings composited from `viz-config`.
    #[serde(flatten)]
    pub connection: viz_config::Client,
    /// Base16 schemes used by the desktop and terminal clients.
    pub theme: ThemeConfig,
}

impl ClientConfig {
    /// Resolves the selected environment, defaulting to this machine.
    ///
    /// # Errors
    /// Returns configuration or socket resolution errors.
    pub fn endpoint(&self, config: Option<&Path>) -> Result<Endpoint, ResolveEndpointError> {
        self.connection.endpoint(config)
    }
}
