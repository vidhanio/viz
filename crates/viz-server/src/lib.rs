//! Durable SQLite storage, daemon lifecycle, thread execution, and bots for
//! the viz server.

pub mod bots;
mod files;
mod rpc;
pub mod server;
pub mod store;
pub mod threads;

pub use crate::server::{ServeError, Server, serve};
