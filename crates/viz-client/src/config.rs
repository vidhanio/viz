//! Lean connection configuration and one-shot connections.

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;
use viz_config::{Component, ConfiguredEndpoint, Endpoint, EnvId, ResolveEndpointError};
use viz_rpc::Client;

/// One configured harness identifier and optional display name.
pub type ConfiguredHarness = (String, Option<String>);

/// Connection-only projection of the `[client]` table.
///
/// Unknown keys such as `[client.theme]` are ignored so the CLI and peers can
/// load connection settings without depending on UI presentation types; full
/// application configuration lives in `viz_app::AppConfig`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    /// Selected configured environment (`None` connects to this machine).
    pub environment: Option<String>,
}

impl ClientConfig {
    /// Loads the `[client]` table, defaulting when absent.
    ///
    /// # Errors
    /// Returns configuration read or parse errors.
    pub fn load(config: Option<&Path>) -> Result<Self, viz_config::Error> {
        Component::Client.load(config)
    }

    /// Every configured endpoint, with this machine's `local` entry first and
    /// configured `[environments.<name>]` peers following in name order.
    ///
    /// # Errors
    /// Returns configuration, socket resolution, or environment name errors.
    pub fn endpoints(
        config: Option<&Path>,
    ) -> Result<Vec<ConfiguredEndpoint>, ResolveEndpointError> {
        Ok(deduplicate_local_endpoints(Endpoint::resolve_all(config)?))
    }

    /// Resolves the explicit environment, then `default_env`, then this
    /// machine. `"local"` always selects the built-in local endpoint.
    ///
    /// # Errors
    /// Returns configuration, socket resolution, or unknown-environment
    /// errors.
    pub fn resolve_target(
        config: Option<&Path>,
        explicit_env: Option<&str>,
        default_env: Option<&str>,
    ) -> Result<ConfiguredEndpoint, ResolveEndpointError> {
        let endpoints = Self::endpoints(config)?;
        let Some(name) = explicit_env.or(default_env) else {
            return endpoints.into_iter().next().ok_or_else(|| {
                ResolveEndpointError::InvalidEnvironment(EnvId::local().to_string())
            });
        };
        let id =
            EnvId::parse(name).map_err(|_error| ResolveEndpointError::Unknown(name.to_owned()))?;
        if let Some(target) = endpoints.iter().find(|target| target.id == id) {
            return Ok(target.clone());
        }
        if id == EnvId::local()
            && let Some(local) = endpoints.iter().find(|target| target.local)
        {
            return Ok(local.clone());
        }
        Err(ResolveEndpointError::Unknown(name.to_owned()))
    }

    /// Resolves explicit `--on` first, then this `[client]` table's
    /// `environment`, then this machine.
    ///
    /// # Errors
    /// Returns configuration, socket resolution, or unknown-environment
    /// errors.
    pub fn select_target(
        &self,
        config: Option<&Path>,
        explicit_env: Option<&str>,
    ) -> Result<ConfiguredEndpoint, ResolveEndpointError> {
        Self::resolve_target(config, explicit_env, self.environment.as_deref())
    }

    /// Resolves this client's selected environment, defaulting to this machine.
    ///
    /// # Errors
    /// Returns configuration or socket resolution errors.
    pub fn endpoint(&self, config: Option<&Path>) -> Result<Endpoint, ResolveEndpointError> {
        Self::resolve_target(config, self.environment.as_deref(), None)
            .map(|target| target.endpoint)
    }

    /// Configured `[server.harnesses.<id>]` declarations for completions.
    ///
    /// # Errors
    /// Returns configuration read or parse errors.
    pub fn configured_harnesses(
        config: Option<&Path>,
    ) -> Result<Vec<ConfiguredHarness>, viz_config::Error> {
        #[derive(Default, Deserialize)]
        struct ServerTable {
            #[serde(default)]
            harnesses: BTreeMap<String, HarnessDeclaration>,
        }
        #[derive(Deserialize)]
        struct HarnessDeclaration {
            #[serde(default)]
            name: Option<String>,
        }
        let table: ServerTable = Component::Server.load(config)?;
        Ok(table
            .harnesses
            .into_iter()
            .map(|(id, harness)| (id, harness.name))
            .collect())
    }
}

/// Collapses duplicate connections to this machine's daemon. When an explicit
/// `[environments.<name>]` resolves to the same local socket as the implicit
/// `"local"` entry, the configured name wins so clients never dial the same
/// daemon twice and duplicate every thread, bot, and repository.
pub(crate) fn deduplicate_local_endpoints(
    endpoints: Vec<ConfiguredEndpoint>,
) -> Vec<ConfiguredEndpoint> {
    let Some(local) = endpoints
        .iter()
        .position(|target| target.id == EnvId::local())
    else {
        return endpoints;
    };
    let local_endpoint = endpoints[local].endpoint.clone();
    let Some(explicit) = endpoints
        .iter()
        .enumerate()
        .find(|(index, target)| *index != local && target.endpoint == local_endpoint)
        .map(|(index, _)| index)
    else {
        return endpoints;
    };
    let mut preferred = endpoints[explicit].clone();
    preferred.local = true;
    let capacity = endpoints.len().saturating_sub(1);
    let mut deduped = Vec::with_capacity(capacity);
    deduped.push(preferred);
    for (index, target) in endpoints.into_iter().enumerate() {
        if index == explicit || target.id == EnvId::local() {
            continue;
        }
        if target.endpoint == local_endpoint {
            continue;
        }
        deduped.push(target);
    }
    deduped
}

/// A negotiated one-shot RPC connection plus the resolved target it used.
#[derive(Debug)]
pub struct OneShotClient {
    pub target: ConfiguredEndpoint,
    pub client: Client,
}

impl OneShotClient {
    /// Connects to a resolved target without starting a background task.
    ///
    /// # Errors
    /// Returns transport or protocol negotiation errors.
    pub async fn connect(target: ConfiguredEndpoint) -> Result<Self, viz_rpc::Error> {
        let client = Client::connect(&target.endpoint).await?;
        Ok(Self { target, client })
    }

    /// Loads `[client]` and connects to explicit `--on`, else
    /// `[client].environment`, else this machine.
    ///
    /// # Errors
    /// Returns configuration, endpoint resolution, or transport errors.
    pub async fn connect_selected(
        config: Option<&Path>,
        explicit_env: Option<&str>,
    ) -> crate::Result<Self> {
        let client_config = ClientConfig::load(config)?;
        let target = client_config.select_target(config, explicit_env)?;
        Ok(Self::connect(target).await?)
    }
}
