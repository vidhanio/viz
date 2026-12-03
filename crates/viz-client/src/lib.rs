//! UI-independent client for the viz workspace.
//!
//! The socket and SSH transport expose typed requests for peers and clients.
//! The pure core owns subscription identity and sequencing. The Tokio driver
//! executes commands and feeds results into that same state machine. Clients
//! with an existing event loop can execute commands on their own schedule.

mod client;
pub mod completion;
mod content;
pub mod core;
pub mod driver;
mod endpoint;
mod error;
pub mod filter;
pub mod git;
pub mod links;
pub mod markdown;
pub mod options;
pub mod placement;
pub mod present;
pub mod question;
mod reconnect;
pub mod session;
pub mod transcript;
pub mod workspace;
pub use viz_protocol as protocol;

pub use crate::{
    client::{Client, Connection},
    content::DownloadedContent,
    driver::Driver,
    endpoint::{Endpoint, ResolveEndpointError},
    error::{Error, Result},
    reconnect::Reconnect,
    session::{LiveConnection, SessionEvent, SessionHandle},
};

mod ssh;
mod transport;

pub use transport::{
    PeerIdentity, SOCKET_IDLE_TIMEOUT, SOCKET_PING_INTERVAL, SOCKET_WRITE_TIMEOUT, Socket, dial,
};
