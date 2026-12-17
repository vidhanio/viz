//! Durable SQLite storage, daemon lifecycle, thread execution, and bots for
//! the viz server.

mod agents;
mod bots;
mod files;
mod rpc;
mod server;
mod store;
mod subscriptions;
mod threads;
mod worktrees;

pub use crate::server::{ServeError, Server, serve};
