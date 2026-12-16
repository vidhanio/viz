//! Seam for the live thread actors owned by the server.

use viz_protocol::RpcError;

/// Handle to the live thread actors; the `ThreadActor` slice plugs in here.
#[derive(Debug)]
pub struct Threads;

impl Threads {
    /// Reports an operation that requires the `ThreadActor` slice.
    #[expect(
        clippy::unused_self,
        reason = "ACP-dependent requests funnel through the Threads handle"
    )]
    pub fn not_implemented(&self, method: &str) -> RpcError {
        RpcError::unavailable(format!("{method} is not implemented yet"))
    }
}
