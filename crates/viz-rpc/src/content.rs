//! Pull-based binary chunks for workspace files, attachments, and entries.

use std::sync::Arc;

use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesOrdered};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use viz_protocol::{
    BlobInfo, ContentRequest, ContentResponse, ContentVariant, EntryId, FileRoot, HarnessRequestId,
    RequestBody, ThreadId, limits, rpc::ErrorCode,
};

use crate::{Client, Error, Result, client::Reply};
const PULL_PIPELINE: usize = 4;

/// A downloaded attachment or workspace file fetched over the content plane.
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

fn missing_revision(method: &'static str) -> Error {
    Error::Rpc {
        method,
        code: ErrorCode::INTERNAL,
        message: "content chunk missing revision".into(),
        git_failure: None,
    }
}

impl Client {
    /// Pulls a thread-owned attachment (or its server-rendered preview
    /// thumbnail) in 256 KiB binary chunks up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// connection closes.
    pub async fn get_attachment(
        &self,
        thread: ThreadId,
        attachment: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        let attachment = attachment.to_owned();
        self.pull_stream(max_bytes, move |id, offset, len| {
            ContentRequest::GetAttachment {
                id,
                thread,
                attachment: attachment.clone(),
                variant,
                offset,
                len,
            }
        })
        .await
    }

    /// Pulls a regular file (or its server-rendered preview thumbnail) in
    /// 256 KiB binary chunks up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// connection closes.
    pub async fn get_file(
        &self,
        root: Option<FileRoot>,
        path: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        let path = path.to_owned();
        self.pull_stream(max_bytes, move |id, offset, len| ContentRequest::GetFile {
            id,
            root: root.clone(),
            path: path.clone(),
            variant,
            offset,
            len,
        })
        .await
    }

    /// Streams original file bytes into a writer with bounded memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the transfer fails, is incomplete, or the writer
    /// fails.
    pub async fn download_file(
        &self,
        root: Option<FileRoot>,
        path: &str,
        destination: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        let path = path.to_owned();
        let (_, total, written) = self
            .pull_stream_to(u64::MAX, destination, move |id, offset, len| {
                ContentRequest::GetFile {
                    id,
                    root: root.clone(),
                    path: path.clone(),
                    variant: ContentVariant::Original,
                    offset,
                    len,
                }
            })
            .await?;
        if written != total {
            return Err(Error::Rpc {
                method: "content.get_file",
                code: ErrorCode::INTERNAL,
                message: "file size changed during download".into(),
                git_failure: None,
            });
        }
        destination.flush().await.map_err(Error::WriteContent)
    }

    /// Pulls a stored transcript entry's complete raw JSON bytes over the
    /// content plane in pipelined 256 KiB binary chunks, restarting cleanly if
    /// the entry's revision changes mid-transfer.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// connection closes.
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

    /// Reads full entry bytes and the stored revision shared by every chunk.
    ///
    /// # Errors
    ///
    /// Returns any download error or a malformed reply missing its revision.
    pub async fn get_entry_revisioned(
        &self,
        thread: ThreadId,
        entry: EntryId,
        max_bytes: usize,
    ) -> Result<(u64, Vec<u8>)> {
        self.get_revisioned_json(
            "content.get_entry",
            max_bytes,
            move |id, rev, offset, len| ContentRequest::GetEntry {
                id,
                thread,
                entry,
                rev,
                offset,
                len,
            },
        )
        .await
    }

    /// Reads a pending request's complete serialized body. The body may be
    /// much larger than a control frame, so it always travels over the content
    /// plane in chunks. A request body is immutable once stored.
    ///
    /// # Errors
    ///
    /// Returns any download error, a malformed reply, or an invalid body.
    pub async fn get_request_body(
        &self,
        thread: ThreadId,
        request: HarnessRequestId,
    ) -> Result<RequestBody> {
        let (_, bytes) = self
            .get_json_once(
                "content.get_request",
                limits::REQUEST_BODY_BYTES,
                &Arc::new(move |id, _, offset, len| ContentRequest::GetRequest {
                    id,
                    thread,
                    request,
                    offset,
                    len,
                }),
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|source| Error::Decode {
            method: "content.get_request",
            source,
        })
    }

    /// Reads one chunk of a pending request body without fetching the rest.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection, a malformed or out-of-order
    /// reply, or [`Error::Closed`] if the connection closes.
    pub async fn get_request_chunk(
        &self,
        thread: ThreadId,
        request: HarnessRequestId,
        offset: u64,
        len: u32,
    ) -> Result<(Vec<u8>, u64)> {
        const METHOD: &str = "content.get_request";
        let (response, payload) = self
            .read_chunk(METHOD, move |id| ContentRequest::GetRequest {
                id,
                thread,
                request,
                offset,
                len,
            })
            .await?;
        match response {
            ContentResponse::Chunk {
                total_size,
                offset: start,
                ..
            } => {
                if start != offset {
                    return Err(Error::Rpc {
                        method: METHOD,
                        code: ErrorCode::INTERNAL,
                        message: "out-of-order content chunk offset".into(),
                        git_failure: None,
                    });
                }
                Ok((payload.to_vec(), total_size))
            }
            _ => Err(Error::Rpc {
                method: METHOD,
                code: ErrorCode::INTERNAL,
                message: "unexpected content chunk response".into(),
                git_failure: None,
            }),
        }
    }

    async fn get_revisioned_json(
        &self,
        method: &'static str,
        max_bytes: usize,
        build: impl Fn(u64, Option<u64>, u64, u32) -> ContentRequest + Send + Sync + 'static,
    ) -> Result<(u64, Vec<u8>)> {
        const ATTEMPTS: usize = 3;
        let build = Arc::new(build);
        for _ in 1..ATTEMPTS {
            match self.get_json_once(method, max_bytes, &build).await {
                Err(Error::Rpc {
                    code: ErrorCode::UNAVAILABLE,
                    ..
                }) => {}
                Ok((Some(rev), bytes)) => return Ok((rev, bytes)),
                Ok((None, _)) => return Err(missing_revision(method)),
                Err(error) => return Err(error),
            }
        }
        match self.get_json_once(method, max_bytes, &build).await? {
            (Some(rev), bytes) => Ok((rev, bytes)),
            (None, _) => Err(missing_revision(method)),
        }
    }

    async fn get_json_once(
        &self,
        method: &'static str,
        max_bytes: usize,
        build: &Arc<impl Fn(u64, Option<u64>, u64, u32) -> ContentRequest + Send + Sync + 'static>,
    ) -> Result<(Option<u64>, Vec<u8>)> {
        let chunk_len = u32::try_from(limits::CONTENT_CHUNK_BYTES).unwrap_or(u32::MAX);
        let first = Arc::clone(build);
        let (resp, payload) = self
            .read_chunk(method, move |id| first(id, None, 0, chunk_len))
            .await?;
        let (total_size, rev, eof) = match resp {
            ContentResponse::Chunk {
                total_size,
                offset,
                eof,
                rev,
                ..
            } => {
                if offset != 0 {
                    return Err(Error::Rpc {
                        method,
                        code: ErrorCode::INTERNAL,
                        message: "out-of-order content chunk offset".into(),
                        git_failure: None,
                    });
                }
                if total_size > max_bytes as u64 || payload.len() > max_bytes {
                    return Err(Error::Rpc {
                        method,
                        code: ErrorCode::INVALID_PARAMS,
                        message: format!("content exceeds {max_bytes}-byte client limit"),
                        git_failure: None,
                    });
                }
                (total_size, rev, eof)
            }
            _ => {
                return Err(Error::Rpc {
                    method,
                    code: ErrorCode::INTERNAL,
                    message: "unexpected content chunk response".into(),
                    git_failure: None,
                });
            }
        };
        let reserve = usize::try_from(total_size).unwrap_or(0).min(max_bytes);
        let mut bytes = Vec::with_capacity(reserve);
        bytes.extend_from_slice(&payload);
        if eof {
            if bytes.len() as u64 != total_size {
                return Err(Error::Rpc {
                    method,
                    code: ErrorCode::INTERNAL,
                    message: "content size changed during download".into(),
                    git_failure: None,
                });
            }
            return Ok((rev, bytes));
        }
        if payload.is_empty() || bytes.len() as u64 >= total_size {
            return Err(Error::Rpc {
                method,
                code: ErrorCode::INTERNAL,
                message: "incomplete content chunk stream".into(),
                git_failure: None,
            });
        }
        let build = Arc::clone(build);
        self.pull_remaining(
            method,
            total_size,
            rev,
            (max_bytes as u64, bytes.len() as u64),
            &mut bytes,
            Arc::new(move |id, offset, len| build(id, rev, offset, len)),
        )
        .await?;
        Ok((rev, bytes))
    }

    /// Streams raw bytes in 256 KiB binary chunks and commits them into the
    /// blob store under a principal-scoped staging lease so a subsequent
    /// `thread.launch`, `thread.send`, or `thread.delegate` request
    /// can claim them without base64 on the control plane.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// connection closes.
    pub async fn stage_blob(&self, name: &str, mime: &str, bytes: &[u8]) -> Result<BlobInfo> {
        let mut guard = self.stream_upload_chunks(bytes).await?;
        let upload = guard.upload;
        let name = name.to_owned();
        let mime = mime.to_owned();
        let expected_size = bytes.len() as u64;
        let method = "content.upload_stage";
        let (resp, _) = self
            .call(
                method,
                move |id| ContentRequest::UploadStage {
                    id,
                    upload,
                    expected_size,
                    name,
                    mime,
                },
                Bytes::new(),
            )
            .await?;
        guard.disarm();
        drop(guard);
        match resp {
            ContentResponse::Uploaded { info, .. } => Ok(info),
            _ => Err(Error::Rpc {
                method,
                code: ErrorCode::INTERNAL,
                message: "unexpected content finish response".into(),
                git_failure: None,
            }),
        }
    }

    async fn stream_upload_chunks(&self, bytes: &[u8]) -> Result<UploadGuard<'_>> {
        let upload = self.transport.start_upload().await?;
        let mut guard = UploadGuard::new(self, upload);
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + limits::CONTENT_CHUNK_BYTES).min(bytes.len());
            let chunk_offset = offset as u64;
            guard.arm();
            let (resp, _) = self
                .call(
                    "content.upload",
                    move |id| ContentRequest::UploadChunk {
                        id,
                        upload,
                        offset: chunk_offset,
                    },
                    Bytes::copy_from_slice(&bytes[offset..end]),
                )
                .await?;
            match resp {
                ContentResponse::UploadAck { .. } => offset = end,
                _ => {
                    return Err(Error::Rpc {
                        method: "content.upload",
                        code: ErrorCode::INTERNAL,
                        message: "unexpected content upload response".into(),
                        git_failure: None,
                    });
                }
            }
        }
        Ok(guard)
    }

    async fn pull_stream(
        &self,
        max_bytes: usize,
        build: impl Fn(u64, u64, u32) -> ContentRequest + Send + Sync + 'static,
    ) -> Result<DownloadedContent> {
        let mut bytes = Vec::new();
        let (mime, total_size, _) = self
            .pull_stream_to(max_bytes as u64, &mut bytes, build)
            .await?;
        Ok(DownloadedContent {
            bytes,
            mime,
            total_size,
        })
    }

    async fn pull_stream_to(
        &self,
        max_bytes: u64,
        destination: &mut (impl AsyncWrite + Unpin),
        build: impl Fn(u64, u64, u32) -> ContentRequest + Send + Sync + 'static,
    ) -> Result<(String, u64, u64)> {
        let chunk_len = u32::try_from(limits::CONTENT_CHUNK_BYTES).unwrap_or(u32::MAX);
        let build = Arc::new(build);
        let first = Arc::clone(&build);
        let (resp, payload) = self
            .read_chunk("content.get", move |id| first(id, 0, chunk_len))
            .await?;
        let (total_size, mime, rev, eof) = match resp {
            ContentResponse::Chunk {
                total_size,
                mime,
                rev,
                offset,
                eof,
                ..
            } => {
                if offset != 0 {
                    return Err(Error::Rpc {
                        method: "content.get",
                        code: ErrorCode::INTERNAL,
                        message: "out-of-order content chunk offset".into(),
                        git_failure: None,
                    });
                }
                if total_size > max_bytes || payload.len() as u64 > total_size {
                    return Err(Error::Rpc {
                        method: "content.get",
                        code: ErrorCode::INVALID_PARAMS,
                        message: format!("content exceeds {max_bytes}-byte client limit"),
                        git_failure: None,
                    });
                }
                (total_size, mime, rev, eof)
            }
            _ => {
                return Err(Error::Rpc {
                    method: "content.get",
                    code: ErrorCode::INTERNAL,
                    message: "unexpected content response".into(),
                    git_failure: None,
                });
            }
        };
        destination
            .write_all(&payload)
            .await
            .map_err(Error::WriteContent)?;
        let mut written = payload.len() as u64;
        if eof {
            if written != total_size {
                return Err(Error::Rpc {
                    method: "content.get",
                    code: ErrorCode::INTERNAL,
                    message: "content size changed during download".into(),
                    git_failure: None,
                });
            }
        } else {
            if written == 0 || written >= total_size {
                return Err(Error::Rpc {
                    method: "content.get",
                    code: ErrorCode::INTERNAL,
                    message: "incomplete content chunk stream".into(),
                    git_failure: None,
                });
            }
            written = self
                .pull_remaining(
                    "content.get",
                    total_size,
                    rev,
                    (total_size, written),
                    destination,
                    build,
                )
                .await?;
        }
        Ok((mime, total_size, written))
    }

    async fn pull_remaining(
        &self,
        method: &'static str,
        total_size: u64,
        expected_rev: Option<u64>,
        (max_bytes, mut written): (u64, u64),
        destination: &mut (impl AsyncWrite + Unpin),
        build: Arc<impl Fn(u64, u64, u32) -> ContentRequest + Send + Sync + 'static>,
    ) -> Result<u64> {
        let chunk_len = u32::try_from(limits::CONTENT_CHUNK_BYTES).unwrap_or(u32::MAX);
        let chunk_step = u64::from(chunk_len);
        let mut next_offset = written;
        let mut in_flight = FuturesOrdered::new();
        let mut saw_eof = false;
        loop {
            while in_flight.len() < PULL_PIPELINE && next_offset < total_size {
                let build = Arc::clone(&build);
                let offset = next_offset;
                in_flight.push_back(async move {
                    (
                        offset,
                        self.read_chunk(method, move |id| build(id, offset, chunk_len))
                            .await,
                    )
                });
                next_offset = next_offset.saturating_add(chunk_step);
            }
            let Some((expected, result)) = in_flight.next().await else {
                break;
            };
            let (resp, payload) = result?;
            match resp {
                ContentResponse::Chunk {
                    total_size: reported_total,
                    rev: reported_rev,
                    offset: reported_offset,
                    eof,
                    ..
                } => {
                    if reported_total != total_size || reported_rev != expected_rev {
                        return Err(Error::Rpc {
                            method,
                            code: ErrorCode::INTERNAL,
                            message: "content changed during download".into(),
                            git_failure: None,
                        });
                    }
                    if reported_offset != expected || expected != written {
                        return Err(Error::Rpc {
                            method,
                            code: ErrorCode::INTERNAL,
                            message: "out-of-order content chunk offset".into(),
                            git_failure: None,
                        });
                    }
                    let end = written.saturating_add(payload.len() as u64);
                    if end > max_bytes {
                        return Err(Error::Rpc {
                            method,
                            code: ErrorCode::INVALID_PARAMS,
                            message: format!("content exceeds {max_bytes}-byte client limit"),
                            git_failure: None,
                        });
                    }
                    destination
                        .write_all(&payload)
                        .await
                        .map_err(Error::WriteContent)?;
                    written = end;
                    if eof {
                        saw_eof = true;
                        break;
                    }
                    if payload.is_empty() {
                        return Err(Error::Rpc {
                            method,
                            code: ErrorCode::INTERNAL,
                            message: "incomplete content chunk stream".into(),
                            git_failure: None,
                        });
                    }
                }
                _ => {
                    return Err(Error::Rpc {
                        method,
                        code: ErrorCode::INTERNAL,
                        message: "unexpected content response".into(),
                        git_failure: None,
                    });
                }
            }
        }
        if !saw_eof || written != total_size {
            return Err(Error::Rpc {
                method,
                code: ErrorCode::INTERNAL,
                message: "content size changed during download".into(),
                git_failure: None,
            });
        }
        Ok(written)
    }

    async fn read_chunk(
        &self,
        method: &'static str,
        header: impl FnOnce(u64) -> ContentRequest + Send + 'static,
    ) -> Result<(ContentResponse, Bytes)> {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let _permit = self.transport.read_permit().await;
            self.call_content(method, header, Bytes::new()).await
        })
        .await
        .map_err(|_| Error::ContentTimeout(method))?
    }

    async fn call(
        &self,
        method: &'static str,
        header: impl FnOnce(u64) -> ContentRequest + Send + 'static,
        payload: Bytes,
    ) -> Result<(ContentResponse, Bytes)> {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.call_content(method, header, payload),
        )
        .await
        .map_err(|_| Error::ContentTimeout(method))?
    }

    async fn call_content(
        &self,
        method: &'static str,
        header: impl FnOnce(u64) -> ContentRequest + Send + 'static,
        payload: Bytes,
    ) -> Result<(ContentResponse, Bytes)> {
        let reply = self.transport.content(method, header, payload).await?;
        let Reply::Content(response, payload) = reply else {
            self.transport
                .close("received an RPC reply to a binary content request");
            return Err(self.transport.closed().await);
        };
        match response {
            ContentResponse::Error { code, message, .. } => Err(Error::Rpc {
                method,
                code,
                message,
                git_failure: None,
            }),
            _ => Ok((response, payload)),
        }
    }
}

/// Sends a best-effort [`ContentRequest::UploadAbort`] if a multi-chunk upload
/// is cancelled or fails. The abort follows any stage already queued, so
/// cancellation discards partial uploads without affecting committed blobs.
struct UploadGuard<'a> {
    client: &'a Client,
    upload: u64,
    armed: bool,
}

impl<'a> UploadGuard<'a> {
    const fn new(client: &'a Client, upload: u64) -> Self {
        Self {
            client,
            upload,
            armed: false,
        }
    }

    const fn arm(&mut self) {
        self.armed = true;
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UploadGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.client.transport.abort_upload(self.upload);
    }
}
