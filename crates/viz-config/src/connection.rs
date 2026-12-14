//! Connection settings common to all viz clients.

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

use crate::{Component, Endpoint, Environment, ResolveEndpointError, SocketPath, Tailnet};

/// The shared `[client]` table, read by every program that talks to a server.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Client {
    /// The server every client connects to.
    pub environment: Option<String>,
    /// The base16 schemes the desktop and terminal clients paint with.
    pub theme: crate::theme::ThemeConfig,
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
