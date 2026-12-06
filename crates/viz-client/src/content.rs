//! Whole-value content reads over a connected client.

use tokio::io::AsyncWriteExt as _;
use viz_protocol::{
    AttachmentContent, Base64Bytes, BlobInfo, ContentVariant, EntryContent, EntryId, FileBytes,
    FileRoot, HarnessRequestId, ReadAttachment, ReadEntry, ReadFileBytes, ReadRequestBody,
    RequestBody, StageBlob, ThreadId,
};

use crate::{Client, Error, Result};

/// A downloaded attachment or workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedContent {
    /// Decoded raw bytes for the requested variant.
    pub bytes: Vec<u8>,
    /// MIME media type reported by the server.
    pub mime: String,
}

fn too_large(method: &'static str, what: &str, total: u64, limit: usize) -> Error {
    Error::Rpc {
        method,
        code: viz_protocol::rpc::ErrorCode::INVALID_PARAMS,
        message: format!(
            "{what} too large to transfer ({} MiB > {} MiB)",
            total.div_ceil(viz_protocol::limits::MIB as u64),
            (limit as u64).div_ceil(viz_protocol::limits::MIB as u64)
        ),
        git_failure: None,
    }
}

fn bounded(
    method: &'static str,
    what: &str,
    max_bytes: usize,
    mime: String,
    data: Base64Bytes,
) -> Result<DownloadedContent> {
    if data.0.len() > max_bytes {
        return Err(too_large(method, what, data.0.len() as u64, max_bytes));
    }
    Ok(DownloadedContent {
        bytes: data.0,
        mime,
    })
}

/// Reads a thread-owned attachment or preview up to `max_bytes`.
///
/// # Errors
///
/// Returns [`Error::Rpc`] when the value is too large.
pub async fn attachment(
    client: &Client,
    thread: ThreadId,
    attachment: &str,
    variant: ContentVariant,
    max_bytes: usize,
) -> Result<DownloadedContent> {
    const METHOD: &str = "attachment.read";
    let AttachmentContent { mime, data } = client
        .request(&ReadAttachment {
            thread,
            attachment: attachment.to_owned(),
            variant,
            max_bytes: max_bytes as u64,
        })
        .await?;
    bounded(METHOD, "attachment", max_bytes, mime, data)
}

/// Reads a regular file or preview up to `max_bytes`.
///
/// # Errors
///
/// Returns [`Error::Rpc`] when the value is too large.
pub async fn file(
    client: &Client,
    root: Option<FileRoot>,
    path: &str,
    variant: ContentVariant,
    max_bytes: usize,
) -> Result<DownloadedContent> {
    const METHOD: &str = "file.read";
    let FileBytes { mime, data } = client
        .request(&ReadFileBytes {
            root,
            path: path.to_owned(),
            variant,
            max_bytes: max_bytes as u64,
        })
        .await?;
    bounded(METHOD, "file", max_bytes, mime, data)
}

/// Writes original file bytes to `destination`.
///
/// The whole value is capped at
/// [`viz_protocol::limits::ATTACHMENT_TOTAL_BYTES`]; the server refuses an
/// oversized file before sending it.
///
/// # Errors
///
/// Returns an error if the transfer or the writer fails.
pub async fn download_file(
    client: &Client,
    root: Option<FileRoot>,
    path: &str,
    destination: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<()> {
    const METHOD: &str = "file.read";
    let limit = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;
    let FileBytes { data, .. } = client
        .request(&ReadFileBytes {
            root,
            path: path.to_owned(),
            variant: ContentVariant::Original,
            max_bytes: limit as u64,
        })
        .await?;
    if data.0.len() > limit {
        return Err(too_large(METHOD, "file", data.0.len() as u64, limit));
    }
    destination
        .write_all(&data.0)
        .await
        .map_err(Error::WriteContent)?;
    destination.flush().await.map_err(Error::WriteContent)
}

/// Reads a stored transcript entry up to `max_bytes`.
///
/// # Errors
///
/// Returns [`Error::Rpc`] when the value is too large.
pub async fn entry(
    client: &Client,
    thread: ThreadId,
    entry: EntryId,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    entry_revisioned(client, thread, entry, max_bytes)
        .await
        .map(|(_, bytes)| bytes)
}

/// Reads entry bytes and the revision they were read at.
///
/// # Errors
///
/// As [`entry`].
pub async fn entry_revisioned(
    client: &Client,
    thread: ThreadId,
    entry: EntryId,
    max_bytes: usize,
) -> Result<(u64, Vec<u8>)> {
    const METHOD: &str = "entry.read";
    let EntryContent { revision, data } = client
        .request(&ReadEntry {
            thread,
            entry,
            max_bytes: max_bytes as u64,
        })
        .await?;
    if data.0.len() > max_bytes {
        return Err(too_large(METHOD, "entry", data.0.len() as u64, max_bytes));
    }
    Ok((revision, data.0))
}

/// Reads the whole body of a pending harness question.
///
/// # Errors
///
/// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
/// connection closes.
pub async fn request_body(
    client: &Client,
    thread: ThreadId,
    request: HarnessRequestId,
) -> Result<RequestBody> {
    client
        .request(&ReadRequestBody {
            thread,
            request,
            max_bytes: viz_protocol::limits::REQUEST_BODY_BYTES as u64,
        })
        .await
}

/// Uploads one whole blob and returns its content-addressed metadata.
///
/// # Errors
///
/// Returns [`Error::Rpc`] when the server rejects or the blob exceeds
/// [`viz_protocol::limits::ATTACHMENT_TOTAL_BYTES`].
pub async fn stage_blob(client: &Client, name: &str, mime: &str, bytes: &[u8]) -> Result<BlobInfo> {
    let limit = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;
    if bytes.len() > limit {
        return Err(too_large("blob.stage", "blob", bytes.len() as u64, limit));
    }
    client
        .request(&StageBlob {
            name: name.to_owned(),
            mime: mime.to_owned(),
            data: Base64Bytes(bytes.to_vec()),
        })
        .await
}
