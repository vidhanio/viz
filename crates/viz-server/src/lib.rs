//! Durable SQLite storage, daemon lifecycle, thread execution, and bots for
//! the viz server.

mod agents;
pub mod bots;
mod files;
mod fork;
mod rpc;
pub mod server;
pub mod store;
pub mod subscriptions;
pub mod threads;
pub mod tools;
pub mod worktrees;

pub use crate::server::{ServeError, Server, serve};
