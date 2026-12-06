//! The transport to a viz server: typed JSON-RPC over newline-delimited JSON,
//! carried by a Unix socket or an SSH command.
//!
//! The server uses it to reach its peers; `viz-client` builds subscriptions,
//! replicas, and presentation on top of it.

mod client;
mod error;
mod line;
mod ssh;

pub use viz_config::{Endpoint, ResolveEndpointError};
pub use viz_protocol as protocol;
pub use viz_protocol::Notification;

pub use crate::{
    client::{Client, Connection, Io, Notifications, PeerIdentity, dial_peer},
    error::{Error, Report, Result, report},
    line::Lines,
};
