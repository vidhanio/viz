//! Complete `[client]` table configuration for viz clients.

use std::path::Path;

use serde::Deserialize;
use viz_config::{ConfiguredEndpoint, Endpoint, EnvId, ResolveEndpointError};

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
    /// Every configured endpoint, with this machine's `local` entry first and
    /// configured `[environments.<name>]` peers following in name order.
    ///
    /// # Errors
    /// Returns configuration, socket resolution, or environment name errors.
    pub fn endpoints(
        config: Option<&Path>,
    ) -> Result<Vec<ConfiguredEndpoint>, ResolveEndpointError> {
        Endpoint::resolve_all(config)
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
        endpoints
            .into_iter()
            .find(|target| target.id == id)
            .ok_or_else(|| ResolveEndpointError::Unknown(name.to_owned()))
    }

    /// Resolves this client's selected environment, defaulting to this machine.
    ///
    /// # Errors
    /// Returns configuration or socket resolution errors.
    pub fn endpoint(&self, config: Option<&Path>) -> Result<Endpoint, ResolveEndpointError> {
        Self::resolve_target(config, self.environment.as_deref(), None)
            .map(|target| target.endpoint)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use viz_config::{Endpoint, EnvId, ResolveEndpointError, SocketPath};

    use super::ClientConfig;

    fn write_config(directory: &Path, text: &str) -> std::path::PathBuf {
        let path = directory.join("config.toml");
        fs::write(&path, text).expect("write test config");
        path
    }

    #[test]
    fn endpoints_order_local_first_and_deduplicate_local() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = write_config(
            directory.path(),
            r#"
[server]
socket = "/tmp/viz-test-local.sock"

[environments.peer]
endpoint = "unix:/tmp/viz-test-peer.sock"

[environments.local]
endpoint = "tailnet://ignored:7650"

[environments.alpha]
endpoint = "local"
"#,
        );
        let endpoints = ClientConfig::endpoints(Some(&path)).expect("resolve endpoints");
        let ids: Vec<&str> = endpoints.iter().map(|target| target.id.as_str()).collect();
        assert_eq!(ids, vec!["local", "alpha", "peer"]);
        assert_eq!(endpoints[0].id, EnvId::local());
        assert!(endpoints[0].local);
        assert_eq!(
            endpoints[0].endpoint,
            Endpoint::Unix(SocketPath::new("/tmp/viz-test-local.sock".into()).expect("socket"))
        );
        assert_eq!(endpoints[1].id, EnvId::parse("alpha").expect("alpha"));
        assert!(endpoints[1].local);
        assert_eq!(endpoints[1].endpoint, endpoints[0].endpoint);
        assert_eq!(endpoints[2].id, EnvId::parse("peer").expect("peer"));
        assert!(!endpoints[2].local);
        assert_eq!(
            endpoints[2].endpoint,
            Endpoint::Unix(SocketPath::new("/tmp/viz-test-peer.sock".into()).expect("socket"))
        );
    }

    #[test]
    fn resolve_target_prefers_explicit_then_default_then_local() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = write_config(
            directory.path(),
            r#"
[server]
socket = "/tmp/viz-test-local.sock"

[environments.alpha]
endpoint = "unix:/tmp/viz-test-alpha.sock"

[environments.peer]
endpoint = "unix:/tmp/viz-test-peer.sock"
"#,
        );
        let explicit = ClientConfig::resolve_target(Some(&path), Some("peer"), Some("alpha"))
            .expect("explicit target");
        assert_eq!(explicit.id, EnvId::parse("peer").expect("peer"));
        let default =
            ClientConfig::resolve_target(Some(&path), None, Some("alpha")).expect("default target");
        assert_eq!(default.id, EnvId::parse("alpha").expect("alpha"));
        let local = ClientConfig::resolve_target(Some(&path), None, None).expect("local target");
        assert_eq!(local.id, EnvId::local());
        assert!(local.local);
        let explicit_local = ClientConfig::resolve_target(Some(&path), Some("local"), Some("peer"))
            .expect("explicit local wins");
        assert_eq!(explicit_local.id, EnvId::local());
        assert!(matches!(
            ClientConfig::resolve_target(Some(&path), Some("missing"), None),
            Err(ResolveEndpointError::Unknown(name)) if name == "missing"
        ));
    }
}
