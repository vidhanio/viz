//! In-process duplex transport so tests can drive a client and a server
//! [`Connection`] in memory without sockets.

use crate::{Connection, RawClient, frame::MAX_FRAME_BYTES};

/// Connects an unnegotiated [`RawClient`] to a server-side [`Connection`] over
/// an in-memory [`tokio::io::duplex`] pipe.
///
/// The connection driver is spawned on the current Tokio runtime; it stops
/// when either side is dropped. Call [`RawClient::negotiate`] once the server
/// side answers `hello`.
#[must_use]
pub fn duplex_pair() -> (RawClient, Connection) {
    let (client_io, server_io) = tokio::io::duplex(MAX_FRAME_BYTES);
    let (connection, driver) = Connection::split(server_io);
    tokio::spawn(driver);
    (RawClient::from_stream(client_io), connection)
}
