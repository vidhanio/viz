//! A thread's claim to act as itself through its MCP tools.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::SegmentId;

/// A segment's id with a proof only its server can mint.
///
/// The proof is a keyed hash of the segment's id under a key the server
/// draws at startup. The server declares it to the session it opens in the
/// segment, as the stdio `viz mcp`'s environment or as the ACP-hosted
/// server's id, and checks it on every tool call, together with the segment
/// still being its thread's open one. So it needs no record, names its
/// thread only through the segment, and lapses when the segment closes (a
/// harness switch, a handoff to a fresh session) or the server restarts.
///
/// Its text form is `<segment>:<proof in hex>`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentBinding {
    pub segment: SegmentId,
    pub proof: [u8; 32],
}

impl SegmentBinding {
    /// The variable that hands a binding to `viz mcp`.
    pub const ENV: &str = "VIZ_BINDING";
}

/// Keeps the proof out of logs.
impl fmt::Debug for SegmentBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentBinding")
            .field("segment", &self.segment)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for SegmentBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.segment)?;
        for byte in self.proof {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// The text is not `<segment>:<64 hex digits>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a segment binding is a segment id, a colon and 64 hex digits")]
pub struct InvalidBinding;

impl FromStr for SegmentBinding {
    type Err = InvalidBinding;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let parse = || {
            let (segment, hex) = text.split_once(':')?;
            if hex.len() != 64 {
                return None;
            }
            let mut proof = [0; 32];
            for (index, byte) in proof.iter_mut().enumerate() {
                let pair = hex.get(2 * index..2 * index + 2)?;
                *byte = u8::from_str_radix(pair, 16).ok()?;
            }
            Some(Self {
                segment: segment.parse().ok()?,
                proof,
            })
        };
        parse().ok_or(InvalidBinding)
    }
}
