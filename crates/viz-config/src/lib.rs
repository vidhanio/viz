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

pub use secrecy::{ExposeSecret, SecretString};

pub use crate::{
    connection::{Client, Connection},
    endpoint::{Endpoint, ResolveEndpointError},
    error::{Error, Result},
    file::{CONFIG_ENV, Component, config_path},
    paths::{MAX_UNIX_SOCKET_PATH, Paths, default_socket, runtime_dir, validate_socket_path},
    secret::{MAX_SECRET_BYTES, ResolveSecretError, Secret},
};
