//! The `[server]` table of the shared viz config file. Runner credentials stay
//! with their runners.

use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use viz_client::Endpoint;
use viz_config::{Component, Connection, Paths, default_socket, validate_socket_path};

#[derive(Debug)]
pub(crate) struct Config {
    pub(crate) environment: String,
    pub(crate) cwd: PathBuf,
    pub(crate) state_dir: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) default_harness: Option<String>,
    pub(crate) harnesses: BTreeMap<String, HarnessConfig>,
    pub(crate) environments: BTreeMap<String, Endpoint>,
}

pub(crate) use viz_acp::HarnessConfig;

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
    command: Option<String>,
}

impl Config {
    pub(crate) fn load(explicit: Option<&Path>) -> Result<Self> {
        let paths = Paths::from_env()?;
        let server: Server = Component::Server
            .load(explicit)
            .context("invalid server configuration")?;
        let environment = server.environment.unwrap_or_else(|| String::from("local"));
        ensure!(
            valid_name(&environment),
            "invalid environment ID {environment:?}"
        );
        let socket = resolve_socket(server.socket)?;
        for (id, harness) in &server.harnesses {
            ensure!(valid_name(id), "invalid harness ID {id:?}");
            ensure!(
                harness
                    .name
                    .as_ref()
                    .is_none_or(|name| !name.trim().is_empty()),
                "harness {id:?} has an empty display name"
            );
            ensure!(
                !harness.command.is_empty(),
                "harness {id:?} has no executable"
            );
        }
        let default_harness = match server.default_harness {
            Some(name) => {
                ensure!(
                    server.harnesses.contains_key(&name),
                    "unconfigured default harness {name:?}"
                );
                Some(name)
            }
            None if server.harnesses.len() == 1 => server.harnesses.keys().next().cloned(),
            None => None,
        };
        let environments = load_peers(server.peers, &environment)?;
        let cwd = working_directory(server.cwd)?;
        Ok(Self {
            environment,
            cwd,
            state_dir: server.state_dir.unwrap_or(paths.state_dir),
            socket,
            default_harness,
            harnesses: server.harnesses,
            environments,
        })
    }
}

/// Reads only the listening socket for the stdio bridge.
pub(crate) fn load_socket(explicit: Option<&Path>) -> Result<PathBuf> {
    #[derive(Default, Deserialize)]
    struct SocketSettings {
        socket: Option<PathBuf>,
    }

    let settings: SocketSettings = Component::Server.load(explicit)?;
    resolve_socket(settings.socket)
}

fn resolve_socket(socket: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = socket {
        validate_socket_path(&path)?;
        Ok(path)
    } else {
        Ok(default_socket()?)
    }
}

fn load_peers(
    raw: BTreeMap<String, PeerFile>,
    local_env: &str,
) -> Result<BTreeMap<String, Endpoint>> {
    let mut environments = BTreeMap::new();
    for (name, peer) in raw {
        ensure!(
            valid_name(&name) && name != local_env,
            "invalid peer environment ID {name:?}"
        );
        ensure!(peer.ssh.is_some(), "peer {name} requires ssh");
        let endpoint = Endpoint::from_connection(&Connection {
            ssh: peer.ssh,
            command: peer.command,
            ..Connection::default()
        })
        .with_context(|| format!("invalid connection for peer {name}"))?;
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
    let cwd = configured.map_or_else(
        || {
            env::var_os("HOME")
                .map(PathBuf::from)
                .context("HOME is unset")
        },
        Ok,
    )?;
    let cwd = cwd
        .canonicalize()
        .with_context(|| format!("resolving working directory {}", cwd.display()))?;
    ensure!(cwd.is_dir(), "server working directory is not a directory");
    Ok(cwd)
}
