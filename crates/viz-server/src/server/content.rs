//! Dedicated binary content-plane WebSocket session
//! (`ConnectionChannel::Content`).
//!
//! Handles pull-based 256 KiB chunk reads for attachments, workspace files,
//! and project icons plus disk-streamed binary uploads without contending with
//! the JSON-RPC control socket or buffering 20 MiB uploads in RAM.

use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::{sync::mpsc, task::JoinSet};
use viz_protocol::{
    ContentRequest, ContentResponse, MethodScope, decode_content_frame_offset,
    encode_content_frame, limits,
};

use super::Server;
use crate::{error::Error, rpc::CallCtx, wire::error_code};

const MAX_IN_FLIGHT: usize = 8;
const MAX_CONCURRENT_UPLOADS: usize = 4;
const OUTGOING_CAPACITY: usize = 32;

/// Runs a content-plane WebSocket session after the `hello` handshake.
pub(super) async fn session(socket: WebSocket, server: Arc<Server>, ctx: CallCtx) -> Result<()> {
    let (mut write, mut read) = socket.split();
    let (outgoing, mut messages) = mpsc::channel::<Message>(OUTGOING_CAPACITY);
    let stop = server.stop.clone();
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                frame = messages.recv() => {
                    let Some(frame) = frame else { break };
                    if write.send(frame).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut uploads: HashMap<u64, mpsc::Sender<UploadOp>> = HashMap::new();
    let mut upload_jobs = JoinSet::new();
    let mut jobs = JoinSet::new();

    let result = async {
        loop {
            tokio::select! {
                () = server.stop.cancelled() => break,
                () = outgoing.closed() => break,
                _ = jobs.join_next(), if !jobs.is_empty() => {},
                _ = upload_jobs.join_next(), if !upload_jobs.is_empty() => {
                    uploads.retain(|_, sender| !sender.is_closed());
                },
                frame = read.next() => {
                    let Some(frame) = frame else { break };
                    let frame = frame?;
                    match frame {
                        Message::Close(_) => break,
                        Message::Binary(bytes) => {
                            let (request, payload) = match decode_content_frame_offset::<ContentRequest>(&bytes) {
                                Ok((req, payload_start)) => (req, bytes.slice(payload_start..)),
                                Err(error) => {
                                    send_error(&outgoing, 0, &Error::invalid(error.to_string())).await?;
                                    continue;
                                }
                            };
                            let (scope, method) = request_scope(&request);
                            if let Err(error) = ctx.require(scope, method) {
                                send_error(&outgoing, request.id(), &error).await?;
                                continue;
                            }
                            let request = match UploadOp::from_request(request, payload) {
                                Ok((upload, op)) => {
                                    queue_upload(
                                        &mut uploads, &mut upload_jobs, &server, &ctx, &outgoing,
                                        upload, op,
                                    ).await?;
                                    continue;
                                }
                                Err(request) => request,
                            };
                            if jobs.len() >= MAX_IN_FLIGHT {
                                send_error(
                                    &outgoing,
                                    request.id(),
                                    &Error::unavailable("too many content requests in flight"),
                                )
                                .await?;
                                continue;
                            }
                            let server = Arc::clone(&server);
                            let outgoing = outgoing.clone();
                            jobs.spawn(async move {
                                if let Err(error) =
                                    handle_request(&server, &outgoing, request).await
                                {
                                    tracing::debug!(%error, "content request ended");
                                }
                            });
                        }
                        Message::Text(_) => {
                            send_error(
                                &outgoing,
                                0,
                                &Error::invalid("content channel accepts binary frames only"),
                            )
                            .await?;
                        }
                        Message::Ping(_) | Message::Pong(_) => {}
                    }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    upload_jobs.abort_all();
    jobs.abort_all();
    writer.abort();
    result
}

const fn request_scope(request: &ContentRequest) -> (MethodScope, &'static str) {
    let attachment = MethodScope::OPERATOR.union(MethodScope::CONNECTOR);
    let stage = attachment.union(MethodScope::PEER_DELEGATION);
    match request {
        ContentRequest::GetAttachment { .. } => (attachment, "content.getAttachment"),
        ContentRequest::GetFile { .. } => (MethodScope::OPERATOR, "content.getFile"),
        ContentRequest::GetProjectIcon { .. } => (MethodScope::OPERATOR, "content.getProjectIcon"),
        ContentRequest::GetEntry { .. } => (attachment, "content.getEntry"),
        ContentRequest::UploadChunk { .. } => (stage, "content.uploadChunk"),
        ContentRequest::UploadStage { .. } => (stage, "content.uploadStage"),
        ContentRequest::UploadFinish { .. } => (attachment, "content.uploadFinish"),
        ContentRequest::UploadAbort { .. } => (stage, "content.uploadAbort"),
    }
}

async fn handle_request(
    server: &Server,
    outgoing: &mpsc::Sender<Message>,
    request: ContentRequest,
) -> Result<()> {
    match request {
        ContentRequest::GetAttachment {
            id,
            thread,
            attachment,
            variant,
            offset,
            len,
        } => {
            let reply = server
                .workspace
                .read_attachment_chunk(thread, &attachment, variant, offset, clamp_chunk_len(len))
                .await;
            send_chunk_reply(outgoing, id, offset, reply).await?;
        }
        ContentRequest::GetFile {
            id,
            root,
            path,
            variant,
            offset,
            len,
        } => {
            let reply = server
                .workspace
                .read_file_chunk(root, &path, variant, offset, clamp_chunk_len(len))
                .await;
            send_chunk_reply(outgoing, id, offset, reply).await?;
        }
        ContentRequest::GetProjectIcon {
            id,
            project,
            etag,
            offset,
            len,
        } => {
            let reply = server
                .workspace
                .read_project_icon_chunk(&project, etag.as_deref(), offset, clamp_chunk_len(len))
                .await;
            send_project_icon_reply(outgoing, id, offset, reply).await?;
        }
        ContentRequest::GetEntry {
            id,
            thread,
            entry,
            rev,
            offset,
            len,
        } => {
            let reply = server
                .workspace
                .read_entry_chunk(thread, entry, rev, offset, clamp_chunk_len(len))
                .await;
            send_entry_chunk_reply(outgoing, id, offset, reply).await?;
        }
        ContentRequest::UploadChunk { .. }
        | ContentRequest::UploadStage { .. }
        | ContentRequest::UploadFinish { .. }
        | ContentRequest::UploadAbort { .. } => unreachable!("uploads routed by the session"),
    }
    Ok(())
}

enum UploadOp {
    Chunk {
        id: u64,
        offset: u64,
        payload: Bytes,
    },
    Finish {
        id: u64,
        thread: Option<viz_protocol::ThreadId>,
        name: String,
        mime: String,
    },
    Abort {
        id: u64,
    },
}

impl UploadOp {
    fn from_request(
        request: ContentRequest,
        payload: Bytes,
    ) -> Result<(u64, Self), ContentRequest> {
        Ok(match request {
            ContentRequest::UploadChunk { id, upload, offset } => (
                upload,
                Self::Chunk {
                    id,
                    offset,
                    payload,
                },
            ),
            ContentRequest::UploadStage {
                id,
                upload,
                name,
                mime,
            } => (
                upload,
                Self::Finish {
                    id,
                    thread: None,
                    name,
                    mime,
                },
            ),
            ContentRequest::UploadFinish {
                id,
                upload,
                thread,
                name,
                mime,
            } => (
                upload,
                Self::Finish {
                    id,
                    thread: Some(thread),
                    name,
                    mime,
                },
            ),
            ContentRequest::UploadAbort { id, upload } => (upload, Self::Abort { id }),
            request => return Err(request),
        })
    }

    const fn id(&self) -> u64 {
        match self {
            Self::Chunk { id, .. } | Self::Finish { id, .. } | Self::Abort { id } => *id,
        }
    }
}

async fn queue_upload(
    uploads: &mut HashMap<u64, mpsc::Sender<UploadOp>>,
    jobs: &mut JoinSet<()>,
    server: &Arc<Server>,
    ctx: &CallCtx,
    outgoing: &mpsc::Sender<Message>,
    upload: u64,
    op: UploadOp,
) -> Result<()> {
    let id = op.id();
    let append = matches!(op, UploadOp::Chunk { .. });
    let sender = if append {
        uploads
            .get(&upload)
            .filter(|sender| !sender.is_closed())
            .cloned()
    } else {
        uploads.remove(&upload)
    };
    if let Some(sender) = sender {
        return if sender.send(op).await.is_ok() {
            Ok(())
        } else {
            send_error(outgoing, id, &Error::invalid("upload handle closed")).await
        };
    }
    if matches!(op, UploadOp::Abort { .. }) {
        return send_upload_ack(outgoing, id, upload, 0).await;
    }
    while jobs.try_join_next().is_some() {}
    uploads.retain(|_, sender| !sender.is_closed());
    if jobs.len() >= MAX_CONCURRENT_UPLOADS {
        return send_error(
            outgoing,
            id,
            &Error::unavailable("too many concurrent uploads"),
        )
        .await;
    }
    let (sender, receiver) = mpsc::channel(MAX_IN_FLIGHT);
    let server = Arc::clone(server);
    let principal = ctx.principal.key();
    let outgoing = outgoing.clone();
    jobs.spawn(async move {
        if let Err(error) = run_upload(&server, &principal, &outgoing, upload, op, receiver).await {
            tracing::debug!(%error, "content upload ended");
        }
    });
    if append {
        uploads.insert(upload, sender);
    }
    Ok(())
}

async fn run_upload(
    server: &Server,
    principal: &str,
    outgoing: &mpsc::Sender<Message>,
    upload: u64,
    first: UploadOp,
    mut inbox: mpsc::Receiver<UploadOp>,
) -> Result<()> {
    let mut staged = None;
    let mut next = Some(first);
    loop {
        match next.take() {
            Some(UploadOp::Chunk {
                id,
                offset,
                payload,
            }) => {
                let result = async {
                    if staged.is_none() {
                        staged = Some(server.workspace.begin_upload().await?);
                    }
                    staged
                        .as_mut()
                        .expect("opened upload")
                        .append(offset, payload)
                        .await
                }
                .await;
                match result {
                    Ok(received) => send_upload_ack(outgoing, id, upload, received).await?,
                    Err(error) => {
                        inbox.close();
                        send_error(outgoing, id, &error).await?;
                        while let Some(op) = inbox.recv().await {
                            send_error(outgoing, op.id(), &error).await?;
                        }
                        return Ok(());
                    }
                }
            }
            Some(UploadOp::Finish {
                id,
                thread,
                name,
                mime,
            }) => {
                let reply = match thread {
                    Some(thread) => {
                        server
                            .workspace
                            .store_committed_attachment(thread, name, mime, staged)
                            .await
                    }
                    None => {
                        server
                            .workspace
                            .stage_committed_blob(principal, name, mime, staged)
                            .await
                    }
                };
                return send_uploaded_reply(outgoing, id, reply).await;
            }
            Some(UploadOp::Abort { id }) => {
                drop(staged);
                return send_upload_ack(outgoing, id, upload, 0).await;
            }
            None => return Ok(()),
        }
        next = inbox.recv().await;
    }
}

async fn send_upload_ack(
    outgoing: &mpsc::Sender<Message>,
    id: u64,
    upload: u64,
    received: u64,
) -> Result<()> {
    send_frame(
        outgoing,
        &ContentResponse::UploadAck {
            id,
            upload,
            received,
        },
        &[],
    )
    .await
}

fn clamp_chunk_len(len: u32) -> usize {
    usize::try_from(len)
        .unwrap_or(limits::CONTENT_CHUNK_BYTES)
        .clamp(1, limits::CONTENT_CHUNK_BYTES)
}

async fn send_uploaded_reply(
    outgoing: &mpsc::Sender<Message>,
    id: u64,
    reply: Result<viz_protocol::BlobInfo, Error>,
) -> Result<()> {
    match reply {
        Ok(info) => send_frame(outgoing, &ContentResponse::Uploaded { id, info }, &[]).await,
        Err(error) => send_error(outgoing, id, &error).await,
    }
}

async fn send_project_icon_reply(
    outgoing: &mpsc::Sender<Message>,
    id: u64,
    offset: u64,
    reply: Result<crate::workspace::ProjectIconChunk, Error>,
) -> Result<()> {
    match reply {
        Ok(crate::workspace::ProjectIconChunk::Chunk {
            bytes,
            total_size,
            mime,
            etag,
        }) => {
            let eof = offset.saturating_add(bytes.len() as u64) >= total_size;
            send_frame(
                outgoing,
                &ContentResponse::Chunk {
                    id,
                    total_size,
                    mime,
                    etag: Some(etag),
                    rev: None,
                    offset,
                    eof,
                },
                &bytes,
            )
            .await
        }
        Ok(crate::workspace::ProjectIconChunk::NotModified { etag }) => {
            send_frame(outgoing, &ContentResponse::NotModified { id, etag }, &[]).await
        }
        Ok(crate::workspace::ProjectIconChunk::Empty) => {
            send_frame(outgoing, &ContentResponse::Empty { id }, &[]).await
        }
        Err(error) => send_error(outgoing, id, &error).await,
    }
}

async fn send_entry_chunk_reply(
    outgoing: &mpsc::Sender<Message>,
    id: u64,
    offset: u64,
    reply: Result<(Vec<u8>, u64, u64), Error>,
) -> Result<()> {
    match reply {
        Ok((chunk, total_size, rev)) => {
            let eof = offset.saturating_add(chunk.len() as u64) >= total_size;
            send_frame(
                outgoing,
                &ContentResponse::Chunk {
                    id,
                    total_size,
                    mime: "application/json".to_owned(),
                    etag: None,
                    rev: Some(rev),
                    offset,
                    eof,
                },
                &chunk,
            )
            .await
        }
        Err(error) => send_error(outgoing, id, &error).await,
    }
}

async fn send_chunk_reply(
    outgoing: &mpsc::Sender<Message>,
    id: u64,
    offset: u64,
    reply: Result<(Vec<u8>, u64, String), Error>,
) -> Result<()> {
    match reply {
        Ok((chunk, total_size, mime)) => {
            let eof = offset.saturating_add(chunk.len() as u64) >= total_size;
            send_frame(
                outgoing,
                &ContentResponse::Chunk {
                    id,
                    total_size,
                    mime,
                    etag: None,
                    rev: None,
                    offset,
                    eof,
                },
                &chunk,
            )
            .await
        }
        Err(error) => send_error(outgoing, id, &error).await,
    }
}

async fn send_error(outgoing: &mpsc::Sender<Message>, id: u64, error: &Error) -> Result<()> {
    send_frame(
        outgoing,
        &ContentResponse::Error {
            id,
            code: error_code(error),
            message: error.to_string(),
        },
        &[],
    )
    .await
}

async fn send_frame(
    outgoing: &mpsc::Sender<Message>,
    header: &ContentResponse,
    payload: &[u8],
) -> Result<()> {
    let bytes = encode_content_frame(header, payload)?;
    let _ = outgoing.send(Message::Binary(bytes.into())).await;
    Ok(())
}
