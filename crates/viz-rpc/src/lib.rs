//! Length-prefixed JSON RPC transport over Unix sockets and admitted tailnet
//! TCP.

mod client;
mod error;
pub mod frame;
mod server;
pub mod tailnet;

pub use viz_config::{Endpoint, ResolveEndpointError, SocketPath, TailnetAddr};
pub use viz_protocol as protocol;

pub use crate::{
    client::Client,
    error::{Error, Result},
    frame::{MAX_FRAME_BYTES, read_frame, read_message, write_frame, write_message},
    server::{Connection, EventSender, IncomingRequest, Responder},
};
