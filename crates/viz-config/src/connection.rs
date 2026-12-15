//! Connection settings common to all viz clients.

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

use crate::{Component, Endpoint, Environment, ResolveEndpointError, SocketPath, Tailnet};

/// Connection settings from the shared `[client]` table.
///
/// The complete `[client]` configuration type lives in `viz-client` and
/// composes these settings with presentation keys such as themes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Client {
    /// The server every client connects to.
    pub environment: Option<String>,
}

impl Client {
    /// Resolve the selected environment, defaulting to this machine.
    ///
    /// # Errors
    /// Returns configuration or socket resolution errors.
    pub fn endpoint(&self, config: Option<&Path>) -> Result<Endpoint, ResolveEndpointError> {
        #[derive(Default, Deserialize)]
        struct Settings {
            socket: Option<SocketPath>,
            tailnet: Option<Tailnet>,
        }
        let settings: Settings = Component::Server.load(config)?;
        let endpoint = if let Some(name) = &self.environment {
            let mut environments: BTreeMap<String, Environment> =
                Component::Environments.load(config)?;
            environments
                .remove(name)
                .ok_or_else(|| ResolveEndpointError::Unknown(name.clone()))?
                .endpoint
        } else {
            Endpoint::Local
        };
        match endpoint {
            Endpoint::Local => Ok(Endpoint::Unix(
                settings.socket.map_or_else(crate::default_socket, Ok)?,
            )),
            Endpoint::Unix(_) | Endpoint::Tailnet(_) => {
                Ok(endpoint.with_localapi(settings.tailnet.as_ref()))
            }
        }
    }
}
