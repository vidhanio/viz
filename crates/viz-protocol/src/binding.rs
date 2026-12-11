//! A thread's claim to act as itself through its MCP tools.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::ThreadId;

/// A thread's id with a proof only its server can mint.
///
/// The proof is a keyed hash of the id under a key the server draws at
/// startup. The server hands it to the
/// thread's `viz mcp` and checks it on the handshake, so it needs no record
/// and lapses when the server restarts, as the thread's harness does.
///
/// Its text form, `<thread>:<proof in hex>`, travels in `viz mcp`'s
/// environment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadBinding {
    pub thread: ThreadId,
    pub proof: [u8; 32],
}

impl ThreadBinding {
    /// The variable that hands a binding to `viz mcp`.
    pub const ENV: &str = "VIZ_BINDING";
}

/// Keeps the proof out of logs.
impl fmt::Debug for ThreadBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadBinding")
            .field("thread", &self.thread)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for ThreadBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.thread)?;
        for byte in self.proof {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// The text is not `<thread>:<64 hex digits>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a thread binding is a thread id, a colon and 64 hex digits")]
pub struct InvalidBinding;

impl FromStr for ThreadBinding {
    type Err = InvalidBinding;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let parse = || {
            let (thread, hex) = text.split_once(':')?;
            if hex.len() != 64 {
                return None;
            }
            let mut proof = [0; 32];
            for (index, byte) in proof.iter_mut().enumerate() {
                let pair = hex.get(2 * index..2 * index + 2)?;
                *byte = u8::from_str_radix(pair, 16).ok()?;
            }
            Some(Self {
                thread: thread.parse().ok()?,
                proof,
            })
        };
        parse().ok_or(InvalidBinding)
    }
}
