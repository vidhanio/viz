//! The transport to a viz server: typed JSON-RPC over newline-delimited JSON,
//! carried by a Unix socket or an SSH command.
//!
//! The server uses it to reach its peers; `viz-client` builds subscriptions,
//! replicas, and presentation on top of it.

mod client;
mod content;
mod endpoint;
mod error;
mod line;
mod ssh;

pub use viz_protocol as protocol;

pub use crate::{
    client::{
        Client, Connection, Io, NotificationEvent, NotificationGap, Notifications, PeerIdentity,
        dial,
    },
    content::DownloadedContent,
    endpoint::{Endpoint, ResolveEndpointError},
    error::{Error, Report, Result, report},
    line::Lines,
};
