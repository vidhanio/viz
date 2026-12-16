//! Durable SQLite storage, daemon lifecycle, and JSON RPC dispatch for the
//! viz server.

mod files;
mod rpc;
pub mod server;
pub mod store;
mod threads;

pub use crate::server::{ServeError, Server, serve};
