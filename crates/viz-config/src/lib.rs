//! Shared configuration for viz's Rust components.
//!
//! One TOML file; each component reads only its own table.

mod connection;
mod endpoint;
mod error;
mod file;
mod host;
mod paths;

pub use host::local_host_fingerprint;
mod secret;
pub mod theme;

pub use secrecy::{ExposeSecret, SecretString};

pub use crate::{
    connection::{Client, Connection},
    endpoint::{Endpoint, ResolveEndpointError, SshEndpoint},
    error::{Error, Result},
    file::{CONFIG_ENV, Component, config_path},
    paths::{ConfigRoot, MAX_UNIX_SOCKET_PATH, SocketPath, StateRoot, default_socket, runtime_dir},
    secret::{MAX_SECRET_BYTES, ResolveSecretError, Secret},
};
