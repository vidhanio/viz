//! Complete `[client]` table configuration for viz clients.

use std::path::Path;

use serde::Deserialize;
use viz_config::{Endpoint, ResolveEndpointError};

use crate::theme::ThemeConfig;

/// The shared `[client]` table, combining connection selection with client
/// presentation configuration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    /// Selected configured environment (`None` connects to this machine).
    pub environment: Option<String>,
    /// Base16 schemes used by the desktop and terminal clients.
    pub theme: ThemeConfig,
}

impl ClientConfig {
    /// Resolves the selected environment, defaulting to this machine.
    ///
    /// # Errors
    /// Returns configuration or socket resolution errors.
    pub fn endpoint(&self, config: Option<&Path>) -> Result<Endpoint, ResolveEndpointError> {
        Endpoint::resolve(self.environment.as_deref(), config)
    }
}
