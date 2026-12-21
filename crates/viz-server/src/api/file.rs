//! File read and browse RPC handlers.

use viz_protocol::{Response, RpcError, methods};

use super::Rpc;
use crate::files;

impl Rpc {
    pub(super) async fn file_read(&self, params: methods::FileRead) -> Result<Response, RpcError> {
        files::read(&params.root, &params.path, params.max_bytes)
            .await
            .map(Response::FileContent)
    }

    pub(super) async fn file_browse(
        &self,
        params: methods::FileBrowse,
    ) -> Result<Response, RpcError> {
        files::browse(&params.root, params.path.as_deref())
            .await
            .map(|entries| Response::Files { entries })
    }
}
