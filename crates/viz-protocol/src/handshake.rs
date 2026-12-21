//! Handshake metadata and tailnet admission refusals.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Wire protocol version spoken by v5 servers and clients.
pub const PROTOCOL_VERSION: u32 = 3;

/// Tailnet admission refusal reason reported by `tailscaled` `whois` checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// Local identity service could not identify both endpoints.
    Unidentified,
    /// Both addresses belong to the same tailnet node.
    SameNode,
    /// At least one node carries ACL tags.
    Tagged,
    /// The two nodes belong to different tailnet users.
    OtherUser,
}

impl Refusal {
    /// Human-readable explanation of why the connection was refused.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Unidentified => "tailnet identity unavailable",
            Self::SameNode => "both endpoints belong to the same tailnet node",
            Self::Tagged => "tagged tailnet nodes cannot connect",
            Self::OtherUser => "the tailnet nodes have different owners",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// Handshake identity and version metadata returned by a server on `Hello`.
///
/// Catalogs (harnesses, bots) live only in [`crate::WorkspaceSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Wire protocol version spoken by the server.
    pub protocol_version: u32,
    /// Configured name of this environment.
    pub environment: String,
    /// Server build version string.
    pub version: String,
    /// Ephemeral identifier minted once per server process; a changed value
    /// after reconnecting means the daemon restarted.
    pub server_instance_id: String,
}
