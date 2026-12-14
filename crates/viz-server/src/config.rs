//! The `[server]` table of the shared viz config file. Runner credentials stay
//! with their runners.

use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Deserialize;
use viz_config::{Component, ConfigRoot, Connection, SocketPath, StateRoot, default_socket};
use viz_rpc::{Endpoint, ResolveEndpointError};

use crate::workspace::bots::platforms::{Connector, Discord};

#[derive(Debug)]
pub(crate) struct Config {
    pub(crate) environment: String,
    pub(crate) cwd: PathBuf,
    pub(crate) state: StateRoot,
    pub(crate) root: ConfigRoot,
    pub(crate) bots: Arc<crate::workspace::bots::Declarations>,
    pub(crate) socket: SocketPath,
    pub(crate) default_harness: Option<String>,
    pub(crate) harnesses: BTreeMap<String, HarnessConfig>,
    pub(crate) environments: BTreeMap<String, Endpoint>,
    /// How bots' Discord accounts connect.
    pub(crate) connector: Arc<dyn Connector>,
}

pub(crate) use viz_acp::HarnessConfig;

/// Why the `[server]` configuration cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(transparent)]
    File(#[from] viz_config::Error),
    #[error("reading assets for bot {handle}")]
    BotAsset {
        handle: viz_protocol::BotHandle,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid environment ID {0:?}")]
    EnvironmentId(String),
    #[error("invalid harness ID {0:?}")]
    HarnessId(String),
    #[error("harness {0:?} has an empty display name")]
    HarnessName(String),
    #[error("harness {0:?} has no executable")]
    HarnessCommand(String),
    #[error("unconfigured default harness {0:?}")]
    DefaultHarness(String),
    #[error("invalid peer environment ID {0:?}")]
    PeerId(String),
    #[error("peer {0} requires ssh")]
    PeerSsh(String),
    #[error("invalid connection for peer {name}")]
    PeerConnection {
        name: String,
        #[source]
        source: ResolveEndpointError,
    },
    #[error("HOME is unset, so the server has no default working directory")]
    NoHome,
    #[error("resolving working directory {path}")]
    WorkingDirectory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("server working directory {0} is not a directory")]
    NotADirectory(PathBuf),
}

type Result<T, E = ConfigError> = std::result::Result<T, E>;

/// Returns `error` unless `condition` holds.
fn check(condition: bool, error: impl FnOnce() -> ConfigError) -> Result<()> {
    if condition { Ok(()) } else { Err(error()) }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Server {
    environment: Option<String>,
    cwd: Option<PathBuf>,
    state_dir: Option<PathBuf>,

    socket: Option<PathBuf>,
    default_harness: Option<String>,
    harnesses: BTreeMap<String, HarnessConfig>,
    peers: BTreeMap<String, PeerFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerFile {
    ssh: Option<String>,
    remote_socket: Option<PathBuf>,
}

fn check_harnesses(server: &Server) -> Result<()> {
    for (id, harness) in &server.harnesses {
        check(valid_name(id), || ConfigError::HarnessId(id.clone()))?;
        check(
            harness
                .name
                .as_ref()
                .is_none_or(|name| !name.trim().is_empty()),
            || ConfigError::HarnessName(id.clone()),
        )?;
        check(!harness.command.is_empty(), || {
            ConfigError::HarnessCommand(id.clone())
        })?;
    }
    Ok(())
}

impl Config {
    pub(crate) fn load(explicit: Option<&Path>) -> Result<Self> {
        let root = ConfigRoot::resolve(explicit)?;
        let server: Server = Component::Server.load(explicit)?;
        check_harnesses(&server)?;
        let environment = server.environment.unwrap_or_else(|| String::from("local"));
        check(valid_name(&environment), || {
            ConfigError::EnvironmentId(environment.clone())
        })?;
        let default_harness = match server.default_harness {
            Some(name) => {
                check(server.harnesses.contains_key(&name), || {
                    ConfigError::DefaultHarness(name.clone())
                })?;
                Some(name)
            }
            None if server.harnesses.len() == 1 => server.harnesses.keys().next().cloned(),
            None => None,
        };
        let socket = resolve_socket(server.socket)?;
        let environments = load_peers(server.peers, &environment)?;
        let cwd = working_directory(server.cwd)?;
        Ok(Self {
            environment,
            cwd,
            state: StateRoot::new(server.state_dir)?,
            bots: Arc::new(crate::workspace::bots::Declarations::load(explicit, &root)?),
            root,
            socket,
            default_harness,
            harnesses: server.harnesses,
            environments,
            connector: Arc::new(Discord),
        })
    }
}

/// Reads only the listening socket, for clients deciding whether to start
/// this machine's server.
pub(crate) fn load_socket(explicit: Option<&Path>) -> Result<SocketPath> {
    #[derive(Default, Deserialize)]
    struct SocketSettings {
        socket: Option<PathBuf>,
    }

    let settings: SocketSettings = Component::Server.load(explicit)?;
    resolve_socket(settings.socket)
}

fn resolve_socket(socket: Option<PathBuf>) -> Result<SocketPath> {
    Ok(match socket {
        Some(path) => SocketPath::new(path)?,
        None => default_socket()?,
    })
}

fn load_peers(
    raw: BTreeMap<String, PeerFile>,
    local_env: &str,
) -> Result<BTreeMap<String, Endpoint>> {
    let mut environments = BTreeMap::new();
    for (name, peer) in raw {
        check(valid_name(&name) && name != local_env, || {
            ConfigError::PeerId(name.clone())
        })?;
        check(peer.ssh.is_some(), || ConfigError::PeerSsh(name.clone()))?;
        let endpoint = Endpoint::from_connection(&Connection {
            ssh: peer.ssh,
            remote_socket: peer.remote_socket,
            ..Connection::default()
        })
        .map_err(|source| ConfigError::PeerConnection {
            name: name.clone(),
            source,
        })?;
        environments.insert(name, endpoint);
    }
    Ok(environments)
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn working_directory(configured: Option<PathBuf>) -> Result<PathBuf> {
    let cwd = match configured {
        Some(cwd) => cwd,
        None => env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or(ConfigError::NoHome)?,
    };
    let cwd = cwd
        .canonicalize()
        .map_err(|source| ConfigError::WorkingDirectory { path: cwd, source })?;
    check(cwd.is_dir(), || ConfigError::NotADirectory(cwd.clone()))?;
    Ok(cwd)
}
