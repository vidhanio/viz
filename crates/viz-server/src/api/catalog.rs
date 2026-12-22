//! Harness catalog RPC handlers.

use viz_protocol::{Response, RpcError, methods};

use super::Rpc;

impl Rpc {
    pub(super) async fn harnesses_refresh(&self) -> Result<Response, RpcError> {
        Ok(Response::Harnesses {
            harnesses: self.catalog.refresh().await,
        })
    }

    pub(super) async fn harnesses_thinking(
        &self,
        params: methods::HarnessesThinking,
    ) -> Result<Response, RpcError> {
        self.catalog
            .learn_thinking(&params.harness, &params.model)
            .await?;
        Ok(Response::Harnesses {
            harnesses: self.catalog.infos(),
        })
    }
}
