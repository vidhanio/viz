//! UI-independent client for the viz workspace.
//!
//! The transport is `viz-rpc`, re-exported here. The pure core owns
//! subscription identity and sequencing. The Tokio driver executes commands and
//! feeds results into that same state machine. Clients with an existing event
//! loop can execute commands on their own schedule.

pub mod attachments;
pub mod commands;
pub mod completion;
pub mod core;
pub mod driver;
pub mod filter;
pub mod git;
pub mod links;
pub mod options;
pub mod pill;
pub mod placement;
pub mod question;
mod reconnect;
pub mod session;
pub mod time;
pub mod workspace;
pub use viz_protocol as protocol;
pub use viz_rpc::{
    Client, Connection, DownloadedContent, Endpoint, Error, NotificationEvent, PeerIdentity,
    Report, ResolveEndpointError, Result, SOCKET_IDLE_TIMEOUT, SOCKET_PING_INTERVAL,
    SOCKET_WRITE_TIMEOUT, Socket, dial, report,
};

pub use crate::{
    driver::Driver,
    reconnect::Reconnect,
    session::{LiveConnection, SessionEvent, SessionHandle},
};
