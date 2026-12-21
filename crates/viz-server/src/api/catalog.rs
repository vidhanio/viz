//! Harness catalog RPC handlers.

use viz_protocol::{Response, RpcError};

use super::Rpc;

impl Rpc {
    pub(super) fn harnesses_refresh() -> Result<Response, RpcError> {
        Err(RpcError::unavailable(
            "harness catalog probing is not yet implemented",
        ))
    }
}
