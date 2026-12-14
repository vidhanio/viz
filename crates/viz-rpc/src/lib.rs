//! The transport to a viz server: typed calls in length-prefixed postcard
//! frames, carried by a Unix socket or admitted tailnet TCP.
//!
//! The server uses it to reach its peers; `viz-client` builds subscriptions,
//! replicas, and presentation on top of it.

mod client;
mod error;
mod frame;
mod mux;
pub mod tailnet;

pub use viz_config::{Endpoint, ResolveEndpointError};
pub use viz_protocol as protocol;
pub use viz_protocol::Notification;

pub use crate::{
    client::{Client, Connection, Io, Notifications, PeerIdentity, dial, handshake},
    error::{Error, Report, Result, report},
    frame::{Frames, write_frame},
    mux::{Incoming, Link, MAX_SESSIONS, OpenError, SESSION_QUEUE},
};
