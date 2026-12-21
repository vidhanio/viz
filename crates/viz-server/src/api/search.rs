//! Transcript full-text search RPC handler.

use viz_protocol::{Response, RpcError, methods};

use super::Rpc;

const DEFAULT_SEARCH_LIMIT: u32 = 50;

impl Rpc {
    pub(super) async fn search(&self, params: methods::Search) -> Result<Response, RpcError> {
        Ok(Response::SearchHits {
            hits: self
                .store
                .search(
                    &params.query,
                    params.thread_id,
                    params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
                )
                .await?,
        })
    }
}
