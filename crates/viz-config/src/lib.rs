//! Shared configuration for viz's Rust components.
//!
//! One TOML file; each component reads only its own table.

mod endpoint;
mod env;
mod error;
mod file;
mod paths;
mod secret;

pub use secrecy::{ExposeSecret, SecretString};

pub use crate::{
    endpoint::{
        ConfiguredEndpoint, Endpoint, Environment, ResolveEndpointError, Tailnet, TailnetAddr,
    },
    env::{EnvId, EnvIdError},
    error::{Error, Result},
    file::{CONFIG_ENV, Component, ConfigFile, THREAD_ENV, config_path, pinned_repos},
    paths::{
        Channel, ConfigRoot, DEV_SANDBOX_ENV, LIVE_ENV, MAX_UNIX_SOCKET_PATH, SocketPath,
        StateRoot, default_socket, runtime_dir,
    },
    secret::{MAX_SECRET_BYTES, ResolveSecretError, Secret},
};
