//! Whole-value reads of attachments, files, entries, request bodies, and
//! uploaded blobs.

use tokio::io::{AsyncWrite, AsyncWriteExt as _};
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
    /// MIME media type reported by the server (e.g., `image/png` for raster
    /// thumbnails).
    pub mime: String,
    /// Total byte size of the variant.
    pub total_size: u64,
}

fn too_large(method: &'static str, max_bytes: usize) -> Error {
    Error::Rpc {
        method,
        code: viz_protocol::rpc::ErrorCode::INVALID_PARAMS,
        message: format!("content exceeds {max_bytes}-byte client limit"),
        git_failure: None,
    }
}

fn bounded(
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

impl Client {
    /// Reads a thread-owned attachment (or its server-rendered preview
    /// thumbnail) up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection, a size over `max_bytes`, or
    /// [`Error::Closed`] if the connection closes.
    pub async fn get_attachment(
        &self,
        thread: ThreadId,
        attachment: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        const METHOD: &str = "attachment.read";
        let AttachmentContent { mime, data } = self
            .request(&ReadAttachment {
                thread,
                attachment: attachment.to_owned(),
                variant,
            })
            .await?;
        bounded(METHOD, max_bytes, mime, data)
    }

    /// Reads a regular file (or its server-rendered preview thumbnail) up to
    /// `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection, a size over `max_bytes`, or
    /// [`Error::Closed`] if the connection closes.
    pub async fn get_file(
        &self,
        root: Option<FileRoot>,
        path: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        const METHOD: &str = "file.read";
        let FileBytes { mime, data } = self
            .request(&ReadFileBytes {
                root,
                path: path.to_owned(),
                variant,
            })
            .await?;
        bounded(METHOD, max_bytes, mime, data)
    }

    /// Writes original file bytes to `destination`.
    ///
    /// # Errors
    ///
    /// Returns an error if the transfer fails or the writer fails.
    pub async fn download_file(
        &self,
        root: Option<FileRoot>,
        path: &str,
        destination: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        let FileBytes { data, .. } = self
            .request(&ReadFileBytes {
                root,
                path: path.to_owned(),
                variant: ContentVariant::Original,
            })
            .await?;
        destination
            .write_all(&data.0)
            .await
            .map_err(Error::WriteContent)?;
        destination.flush().await.map_err(Error::WriteContent)
    }

    /// Reads the full bytes of a stored transcript entry up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection, a size over `max_bytes`, or
    /// [`Error::Closed`] if the connection closes.
    pub async fn get_entry(
        &self,
        thread: ThreadId,
        entry: EntryId,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        self.get_entry_revisioned(thread, entry, max_bytes)
            .await
            .map(|(_, bytes)| bytes)
    }

    /// Reads full entry bytes and the stored revision they were read at.
    ///
    /// # Errors
    ///
    /// As [`Self::get_entry`].
    pub async fn get_entry_revisioned(
        &self,
        thread: ThreadId,
        entry: EntryId,
        max_bytes: usize,
    ) -> Result<(u64, Vec<u8>)> {
        const METHOD: &str = "entry.read";
        let EntryContent { revision, data } = self.request(&ReadEntry { thread, entry }).await?;
        if data.0.len() > max_bytes {
            return Err(too_large(METHOD, max_bytes));
        }
        Ok((revision, data.0))
    }

    /// Reads the whole body of a pending harness question.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// connection closes.
    pub async fn get_request_body(
        &self,
        thread: ThreadId,
        request: HarnessRequestId,
    ) -> Result<RequestBody> {
        self.request(&ReadRequestBody { thread, request }).await
    }

    /// Uploads one whole blob and returns its content-addressed metadata.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] when the server rejects or the blob exceeds
    /// [`viz_protocol::limits::ATTACHMENT_TOTAL_BYTES`], or [`Error::Closed`]
    /// if the connection closes.
    pub async fn stage_blob(&self, name: &str, mime: &str, bytes: &[u8]) -> Result<BlobInfo> {
        self.request(&StageBlob {
            name: name.to_owned(),
            mime: mime.to_owned(),
            data: Base64Bytes(bytes.to_vec()),
        })
        .await
    }
}
