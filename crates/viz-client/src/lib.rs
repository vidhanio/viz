//! JSON-RPC client over the private Unix socket or its OpenSSH bridge.

mod client;
mod content;
mod endpoint;
mod error;
pub use viz_protocol as protocol;

pub use crate::{
    client::{Client, Connection},
    content::{ContentClient, DownloadedContent, ProjectIconFetch},
    endpoint::{Endpoint, ResolveEndpointError},
    error::{Error, Result},
};

mod ssh;
mod transport;

pub use transport::{
    PeerIdentity, SOCKET_IDLE_TIMEOUT, SOCKET_PING_INTERVAL, SOCKET_WRITE_TIMEOUT, Socket, dial,
};
