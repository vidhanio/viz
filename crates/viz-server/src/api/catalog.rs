//! Harness catalog RPC handlers.

use viz_protocol::{Response, RpcError};

use super::Rpc;

impl Rpc {
    pub(super) async fn harnesses_refresh(&self) -> Result<Response, RpcError> {
        Ok(Response::Harnesses {
            harnesses: self.catalog.refresh().await,
        })
    }
}
