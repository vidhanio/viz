//! Whole-value reads of attachments, files, entries, request bodies, and
//! uploaded blobs.

use viz_protocol::Base64Bytes;

use crate::{Error, Result};

/// A downloaded attachment or workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedContent {
    /// Decoded raw bytes for the requested variant.
    pub bytes: Vec<u8>,
    /// MIME media type reported by the server (e.g., `image/png` for raster
    /// thumbnails).
    pub mime: String,
    /// Total byte size of the variant.
    pub total_size: u64,
}

pub fn too_large(method: &'static str, max_bytes: usize) -> Error {
    Error::Rpc {
        method,
        code: viz_protocol::rpc::ErrorCode::INVALID_PARAMS,
        message: format!("content exceeds {max_bytes}-byte client limit"),
        git_failure: None,
    }
}

pub fn bounded(
    method: &'static str,
    max_bytes: usize,
    mime: String,
    data: Base64Bytes,
) -> Result<DownloadedContent> {
    if data.0.len() > max_bytes {
        return Err(too_large(method, max_bytes));
    }
    Ok(DownloadedContent {
        total_size: data.0.len() as u64,
        bytes: data.0,
        mime,
    })
}
