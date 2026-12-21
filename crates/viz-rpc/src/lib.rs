//! Length-prefixed JSON RPC transport over Unix sockets and admitted tailnet
//! TCP.

mod client;
mod duplex;
mod error;
pub mod frame;
mod server;
pub mod tailnet;

pub use viz_config::{Endpoint, ResolveEndpointError, SocketPath, TailnetAddr};
pub use viz_protocol as protocol;

pub use crate::{
    client::{Client, RawClient},
    duplex::duplex_pair,
    error::{Error, Result},
    frame::{JsonCodec, MAX_FRAME_BYTES, decode_message, encode_message},
    server::{Connection, EventSender, IncomingRequest, Responder},
};
