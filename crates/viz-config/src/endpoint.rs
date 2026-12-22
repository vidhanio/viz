//! Validated local and tailnet endpoints.
use std::{
    collections::BTreeMap,
    fmt,
    net::{Ipv6Addr, SocketAddr},
    path::Path,
    str::FromStr,
};

use serde::Deserialize;

use crate::{Component, EnvId, SocketPath};

/// A configured environment.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    /// How to reach this daemon.
    pub endpoint: Endpoint,
}

/// One resolved environment endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredEndpoint {
    /// Environment identifier (`"local"` for this machine).
    pub id: EnvId,
    /// Connectable endpoint after applying server defaults.
    pub endpoint: Endpoint,
    /// Whether this endpoint reaches this machine's daemon.
    pub local: bool,
}

/// A server endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum Endpoint {
    /// This machine's server.
    Local,
    /// A private Unix socket.
    Unix(SocketPath),
    /// A mutually admitted TCP connection.
    Tailnet(TailnetAddr),
}

/// Listener and local identity service.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Tailnet {
    /// TCP bind address.
    pub listen: SocketAddr,
    /// Host tailscaled Unix socket.
    pub localapi: SocketPath,
}

const PORT: u16 = 7650;

impl Default for Tailnet {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT)),
            localapi: SocketPath::tailscaled(),
        }
    }
}

/// TCP authority and the local socket used to authenticate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailnetAddr {
    authority: String,
    localapi: SocketPath,
}

impl TailnetAddr {
    /// Host and explicit port.
    #[must_use]
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// Local identity service.
    #[must_use]
    pub const fn localapi(&self) -> &SocketPath {
        &self.localapi
    }
}

#[derive(Default, Deserialize)]
struct ServerSettings {
    socket: Option<SocketPath>,
    tailnet: Option<Tailnet>,
}

impl ServerSettings {
    fn load(config: Option<&Path>) -> Result<Self, ResolveEndpointError> {
        Ok(Component::Server.load(config)?)
    }

    fn resolve(&self, endpoint: Endpoint) -> Result<Endpoint, ResolveEndpointError> {
        match endpoint {
            Endpoint::Local => Ok(Endpoint::Unix(
                self.socket.clone().map_or_else(crate::default_socket, Ok)?,
            )),
            Endpoint::Unix(_) | Endpoint::Tailnet(_) => {
                Ok(endpoint.with_localapi(self.tailnet.as_ref()))
            }
        }
    }
}

impl Endpoint {
    /// Resolves the endpoint for `environment` from configuration, defaulting
    /// to this machine when `None`.
    ///
    /// # Errors
    /// Returns configuration or socket resolution errors.
    pub fn resolve(
        environment: Option<&str>,
        config: Option<&Path>,
    ) -> Result<Self, ResolveEndpointError> {
        let settings = ServerSettings::load(config)?;
        let endpoint = match environment.filter(|name| *name != "local") {
            Some(name) => {
                let id = EnvId::parse(name)
                    .map_err(|_error| ResolveEndpointError::InvalidEnvironment(name.to_owned()))?;
                let mut environments: BTreeMap<String, Environment> =
                    Component::Environments.load(config)?;
                environments
                    .remove(id.as_str())
                    .ok_or_else(|| ResolveEndpointError::Unknown(name.to_owned()))?
                    .endpoint
            }
            None => Self::Local,
        };
        settings.resolve(endpoint)
    }

    /// Resolves this machine and every configured `[environments.<name>]`
    /// into connectable endpoints, with the built-in `local` entry first.
    /// Configured entries keep their configured names in sorted order; a
    /// configured `[environments.local]` table is ignored since the built-in
    /// local endpoint always owns `"local"`.
    ///
    /// # Errors
    /// Returns configuration, socket resolution, or environment name errors.
    pub fn resolve_all(
        config: Option<&Path>,
    ) -> Result<Vec<ConfiguredEndpoint>, ResolveEndpointError> {
        let settings = ServerSettings::load(config)?;
        let mut endpoints = vec![ConfiguredEndpoint {
            id: EnvId::local(),
            endpoint: settings.resolve(Self::Local)?,
            local: true,
        }];
        let environments: BTreeMap<String, Environment> = Component::Environments.load(config)?;
        for (name, environment) in environments {
            if name == "local" {
                continue;
            }
            let id = EnvId::parse(&name)
                .map_err(|_error| ResolveEndpointError::InvalidEnvironment(name))?;
            let local = matches!(environment.endpoint, Self::Local);
            let endpoint = settings.resolve(environment.endpoint)?;
            endpoints.push(ConfiguredEndpoint {
                id,
                endpoint,
                local,
            });
        }
        Ok(endpoints)
    }

    /// Bind a TCP destination to this machine's identity service.
    #[must_use]
    pub fn with_localapi(mut self, settings: Option<&Tailnet>) -> Self {
        if let (Self::Tailnet(addr), Some(settings)) = (&mut self, settings) {
            addr.localapi = settings.localapi.clone();
        }
        self
    }
}

impl TryFrom<String> for Endpoint {
    type Error = ResolveEndpointError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl FromStr for Endpoint {
    type Err = ResolveEndpointError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "local" {
            return Ok(Self::Local);
        }
        if let Some(path) = value.strip_prefix("unix:") {
            return Ok(Self::Unix(SocketPath::new(path.into())?));
        }
        let raw = value
            .strip_prefix("tailnet://")
            .ok_or(ResolveEndpointError::Invalid)?;
        let (host, port) = if raw.ends_with(']') {
            (raw, PORT)
        } else if let Some((host, port)) = raw.rsplit_once(':') {
            (
                host,
                port.parse::<std::num::NonZeroU16>()
                    .map_err(|_invalid| ResolveEndpointError::Invalid)?
                    .get(),
            )
        } else {
            (raw, PORT)
        };
        if let Some(ip) = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
        {
            ip.parse::<Ipv6Addr>()
                .map_err(|_invalid| ResolveEndpointError::Invalid)?;
        } else if host.len() > 254
            || host
                .strip_suffix('.')
                .unwrap_or(host)
                .split('.')
                .any(|part| {
                    part.is_empty()
                        || part.len() > 63
                        || part.starts_with('-')
                        || part.ends_with('-')
                        || !part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
        {
            return Err(ResolveEndpointError::Invalid);
        }
        Ok(Self::Tailnet(TailnetAddr {
            authority: format!("{host}:{port}"),
            localapi: SocketPath::tailscaled(),
        }))
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => f.write_str("local"),
            Self::Unix(path) => write!(f, "unix:{}", path.as_str()),
            Self::Tailnet(addr) => write!(f, "tailnet://{}", addr.authority),
        }
    }
}

/// Invalid endpoint configuration.
#[derive(Debug, thiserror::Error)]
pub enum ResolveEndpointError {
    /// Invalid address.
    #[error("expected local, unix:/absolute/path or tailnet://host[:port]")]
    Invalid,
    /// Invalid Unix socket.
    #[error(transparent)]
    Socket(#[from] crate::Error),
    /// Unknown client target.
    #[error("unknown environment {0}")]
    Unknown(String),
    /// Configured environment name is empty or contains invalid characters.
    #[error("invalid environment name {0:?}")]
    InvalidEnvironment(String),
}
