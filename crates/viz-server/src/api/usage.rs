//! Subscription usage RPC handler.

use viz_protocol::{Response, RpcError};

use super::{Rpc, subscriptions_error};

impl Rpc {
    pub(super) async fn subscriptions_refresh(&self) -> Result<Response, RpcError> {
        self.subscriptions
            .refresh()
            .await
            .map(|subscriptions| Response::Subscriptions { subscriptions })
            .map_err(subscriptions_error)
    }
}
