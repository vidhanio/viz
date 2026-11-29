//! Dedicated content-plane WebSocket client carrying pull-based binary chunks
//! and thumbnails separately from the control-plane RPC connection.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesOrdered};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio_tungstenite::tungstenite::Message;
use viz_protocol::{
    BlobInfo, ClientInfo, ConnectionChannel, ContentRequest, ContentResponse, ContentVariant,
    EntryId, FileRoot, HelloParams, PROTOCOL_RANGE, ThreadId, decode_content_frame_offset,
    encode_content_frame, limits, rpc::ErrorCode,
};

use crate::{Endpoint, Error, PeerIdentity, Result, transport::Transport};
const OUTGOING_CAPACITY: usize = 64;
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

/// Dedicated bulk-content WebSocket handle. Cheap to clone; pull requests may
/// run concurrently without blocking control-plane RPCs.
#[derive(Debug, Clone)]
pub struct ContentClient {
    transport: Transport<(ContentResponse, Bytes)>,
    next_upload: Arc<AtomicU64>,
}

impl ContentClient {
    /// Connects a dedicated content-plane WebSocket to `endpoint`, performing
    /// the standard `hello` handshake with [`ConnectionChannel::Content`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`], [`Error::Rpc`], or [`Error::Protocol`] if
    /// connecting or handshaking fails.
    pub async fn connect(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
    ) -> Result<Self> {
        Self::connect_with_peer(endpoint, info, environment, None).await
    }

    /// Connects a persistent content channel scoped to peer uploads.
    ///
    /// # Errors
    ///
    /// As [`Self::connect`].
    pub async fn connect_peer(
        endpoint: &Endpoint,
        info: ClientInfo,
        peer: PeerIdentity<'_>,
    ) -> Result<Self> {
        Self::connect_with_peer(
            endpoint,
            info,
            Some(peer.destination.to_owned()),
            Some(peer),
        )
        .await
    }

    async fn connect_with_peer(
        endpoint: &Endpoint,
        info: ClientInfo,
        environment: Option<String>,
        peer: Option<PeerIdentity<'_>>,
    ) -> Result<Self> {
        let (transport, _) = Transport::connect(
            endpoint,
            HelloParams {
                supported: PROTOCOL_RANGE,
                client: info,
                environment,
                channel: ConnectionChannel::Content,
            },
            peer,
            limits::MAX_CONTENT_FRAME_BYTES,
            OUTGOING_CAPACITY,
            |message, pending| {
                let Message::Binary(bytes) = message else {
                    return true;
                };
                match decode_content_frame_offset::<ContentResponse>(&bytes) {
                    Ok((response, start)) => {
                        pending.resolve(&response.id(), (response, bytes.slice(start..)));
                        true
                    }
                    Err(error) => {
                        tracing::warn!(%error, "invalid binary content frame from server");
                        false
                    }
                }
            },
        )
        .await?;
        Ok(Self {
            transport,
            next_upload: Arc::new(AtomicU64::new(1)),
        })
    }

    /// Whether this connection has disconnected.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.transport.is_closed()
    }

    /// Closes this content WebSocket and fails any in-flight transfers.
    pub fn close(&self) {
        self.transport.close();
    }

    /// Pulls a thread-owned attachment (or its server-rendered preview
    /// thumbnail) in 256 KiB binary chunks up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// content socket disconnects.
    pub async fn get_attachment(
        &self,
        thread: ThreadId,
        attachment: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        self.pull_stream(max_bytes, |id, offset, len| ContentRequest::GetAttachment {
            id,
            thread,
            attachment: attachment.to_owned(),
            variant,
            offset,
            len,
        })
        .await
    }

    /// Pulls a workspace-confined file (or its server-rendered preview
    /// thumbnail) in 256 KiB binary chunks up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// content socket disconnects.
    pub async fn get_file(
        &self,
        root: FileRoot,
        path: &str,
        variant: ContentVariant,
        max_bytes: usize,
    ) -> Result<DownloadedContent> {
        self.pull_stream(max_bytes, |id, offset, len| ContentRequest::GetFile {
            id,
            root: root.clone(),
            path: path.to_owned(),
            variant,
            offset,
            len,
        })
        .await
    }

    /// Streams original workspace file bytes into a writer with bounded memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the transfer fails, is incomplete, or the writer
    /// fails.
    pub async fn download_file(
        &self,
        root: FileRoot,
        path: &str,
        destination: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        let (_, total, written) = self
            .pull_stream_to(u64::MAX, destination, |id, offset, len| {
                ContentRequest::GetFile {
                    id,
                    root: root.clone(),
                    path: path.to_owned(),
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
    /// content socket disconnects.
    pub async fn get_entry(
        &self,
        thread: ThreadId,
        entry: EntryId,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        const MAX_RETRIES: usize = 3;
        for attempt in 0..MAX_RETRIES {
            match self.get_entry_once(thread, entry, max_bytes).await {
                Ok(bytes) => return Ok(bytes),
                Err(Error::Rpc {
                    code: ErrorCode::UNAVAILABLE,
                    ..
                }) if attempt + 1 < MAX_RETRIES => {}
                Err(error) => return Err(error),
            }
        }
        Err(Error::Rpc {
            method: "content.get_entry",
            code: ErrorCode::UNAVAILABLE,
            message: "entry changed repeatedly while streaming".into(),
            git_failure: None,
        })
    }

    async fn get_entry_once(
        &self,
        thread: ThreadId,
        entry: EntryId,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let chunk_len = u32::try_from(limits::CONTENT_CHUNK_BYTES).unwrap_or(u32::MAX);
        let first_id = self.transport.next_id();
        let first_req = ContentRequest::GetEntry {
            id: first_id,
            thread,
            entry,
            rev: None,
            offset: 0,
            len: chunk_len,
        };
        let (resp, payload) = self.call("content.get_entry", &first_req, &[]).await?;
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
                        method: "content.get_entry",
                        code: ErrorCode::INTERNAL,
                        message: "out-of-order entry chunk offset".into(),
                        git_failure: None,
                    });
                }
                if total_size > max_bytes as u64 || payload.len() > max_bytes {
                    return Err(Error::Rpc {
                        method: "content.get_entry",
                        code: ErrorCode::INVALID_PARAMS,
                        message: format!("entry exceeds {max_bytes}-byte client limit"),
                        git_failure: None,
                    });
                }
                (total_size, rev, eof)
            }
            _ => {
                return Err(Error::Rpc {
                    method: "content.get_entry",
                    code: ErrorCode::INTERNAL,
                    message: "unexpected entry chunk response".into(),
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
                    method: "content.get_entry",
                    code: ErrorCode::INTERNAL,
                    message: "entry size changed during download".into(),
                    git_failure: None,
                });
            }
            return Ok(bytes);
        }
        if payload.is_empty() || bytes.len() as u64 >= total_size {
            return Err(Error::Rpc {
                method: "content.get_entry",
                code: ErrorCode::INTERNAL,
                message: "incomplete entry chunk stream".into(),
                git_failure: None,
            });
        }
        self.pull_remaining(
            "content.get_entry",
            total_size,
            rev,
            (max_bytes as u64, bytes.len() as u64),
            &mut bytes,
            |id, offset, len| ContentRequest::GetEntry {
                id,
                thread,
                entry,
                rev,
                offset,
                len,
            },
        )
        .await?;
        Ok(bytes)
    }

    /// Streams raw bytes in 256 KiB binary chunks and commits them into the
    /// blob store under a principal-scoped staging lease so a subsequent
    /// `thread.launch`, `thread.send`, or `task.delegate` request
    /// can claim them without base64 on the control plane.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// content socket disconnects.
    pub async fn stage_blob(&self, name: &str, mime: &str, bytes: &[u8]) -> Result<BlobInfo> {
        let guard = self.stream_upload_chunks(bytes).await?;
        let id = self.transport.next_id();
        let stage = ContentRequest::UploadStage {
            id,
            upload: guard.upload,
            name: name.to_owned(),
            mime: mime.to_owned(),
        };
        self.finish_upload(&stage, "content.upload_stage", guard)
            .await
    }

    /// Streams raw attachment bytes in 256 KiB binary chunks and commits them
    /// directly to `thread`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Rpc`] on server rejection or [`Error::Closed`] if the
    /// content socket disconnects.
    pub async fn upload_attachment(
        &self,
        thread: ThreadId,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<BlobInfo> {
        let guard = self.stream_upload_chunks(bytes).await?;
        let id = self.transport.next_id();
        let finish = ContentRequest::UploadFinish {
            id,
            upload: guard.upload,
            thread,
            name: name.to_owned(),
            mime: mime.to_owned(),
        };
        self.finish_upload(&finish, "content.upload_finish", guard)
            .await
    }

    async fn stream_upload_chunks(&self, bytes: &[u8]) -> Result<UploadGuard<'_>> {
        let upload = self.next_upload.fetch_add(1, Ordering::Relaxed);
        let mut guard = UploadGuard::new(self, upload);
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + limits::CONTENT_CHUNK_BYTES).min(bytes.len());
            let id = self.transport.next_id();
            let req = ContentRequest::UploadChunk {
                id,
                upload,
                offset: offset as u64,
            };
            guard.arm();
            let (resp, _) = self
                .call("content.upload", &req, &bytes[offset..end])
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

    async fn finish_upload(
        &self,
        req: &ContentRequest,
        method: &'static str,
        mut guard: UploadGuard<'_>,
    ) -> Result<BlobInfo> {
        let (resp, _) = self
            .call_with_on_sent(method, req, &[], || guard.disarm())
            .await?;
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

    async fn pull_stream(
        &self,
        max_bytes: usize,
        build: impl FnMut(u64, u64, u32) -> ContentRequest,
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
        mut build: impl FnMut(u64, u64, u32) -> ContentRequest,
    ) -> Result<(String, u64, u64)> {
        let chunk_len = u32::try_from(limits::CONTENT_CHUNK_BYTES).unwrap_or(u32::MAX);
        let first_id = self.transport.next_id();
        let first_req = build(first_id, 0, chunk_len);
        let (resp, payload) = self.call("content.get", &first_req, &[]).await?;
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
        mut build: impl FnMut(u64, u64, u32) -> ContentRequest,
    ) -> Result<u64> {
        let chunk_len = u32::try_from(limits::CONTENT_CHUNK_BYTES).unwrap_or(u32::MAX);
        let chunk_step = u64::from(chunk_len);
        let mut next_offset = written;
        let mut in_flight = FuturesOrdered::new();
        let mut saw_eof = false;
        loop {
            while in_flight.len() < PULL_PIPELINE && next_offset < total_size {
                let req = build(self.transport.next_id(), next_offset, chunk_len);
                in_flight.push_back(self.fetch_chunk(method, next_offset, req));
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

    async fn fetch_chunk(
        &self,
        method: &'static str,
        expected: u64,
        req: ContentRequest,
    ) -> (u64, Result<(ContentResponse, Bytes)>) {
        (expected, self.call(method, &req, &[]).await)
    }

    async fn call(
        &self,
        method: &'static str,
        header: &ContentRequest,
        payload: &[u8],
    ) -> Result<(ContentResponse, Bytes)> {
        self.call_with_on_sent(method, header, payload, || {}).await
    }

    async fn call_with_on_sent(
        &self,
        method: &'static str,
        header: &ContentRequest,
        payload: &[u8],
        on_sent: impl FnOnce(),
    ) -> Result<(ContentResponse, Bytes)> {
        let frame = encode_content_frame(header, payload).map_err(|error| Error::Rpc {
            method,
            code: ErrorCode::INVALID_PARAMS,
            message: error.to_string(),
            git_failure: None,
        })?;
        let (response, payload) = self
            .transport
            .call_with_on_sent(header.id(), Message::Binary(Bytes::from(frame)), on_sent)
            .await?;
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
/// is cancelled or fails before its `UploadStage`/`UploadFinish` frame is sent,
/// preventing leaked server temp files and upload-slot exhaustion.
struct UploadGuard<'a> {
    client: &'a ContentClient,
    upload: u64,
    armed: bool,
}

impl<'a> UploadGuard<'a> {
    const fn new(client: &'a ContentClient, upload: u64) -> Self {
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
        let abort = ContentRequest::UploadAbort {
            id: self.client.transport.next_id(),
            upload: self.upload,
        };
        if let Ok(frame) = encode_content_frame(&abort, &[]) {
            self.client
                .transport
                .send_fire_and_forget(Message::Binary(Bytes::from(frame)));
        }
    }
}
