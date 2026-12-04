//! The transport to a viz server: typed JSON-RPC requests and pull-based
//! content over a WebSocket, carried by a Unix socket or an SSH command.
//!
//! The server uses it to reach its peers; `viz-client` builds subscriptions,
//! replicas, and presentation on top of it.

mod client;
mod content;
mod endpoint;
mod error;
mod ssh;
mod transport;

pub use viz_protocol as protocol;

pub use crate::{
    client::{Client, Connection, NotificationEvent, NotificationGap, Notifications},
    content::DownloadedContent,
    endpoint::{Endpoint, ResolveEndpointError},
    error::{Error, Report, Result, report},
    transport::{
        PeerIdentity, SOCKET_IDLE_TIMEOUT, SOCKET_PING_INTERVAL, SOCKET_WRITE_TIMEOUT, Socket, dial,
    },
};
