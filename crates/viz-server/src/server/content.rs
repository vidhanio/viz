//! Pull-based binary transfers multiplexed with workspace RPCs.

use std::{collections::HashMap, sync::Arc};

use axum::extract::ws::Message;
use bytes::Bytes;
use tokio::{sync::mpsc, task::JoinSet};
use viz_protocol::{
    ContentRequest, ContentResponse, HarnessRequestId, MethodScope, ThreadId,
    decode_content_frame_offset, encode_content_frame, limits,
};

use super::{Server, session::SessionError};

type Result<T, E = SessionError> = std::result::Result<T, E>;
use crate::{error::Error, rpc::CallCtx, wire::error_code};

const MAX_CONTENT_REQUESTS: usize = 8;
const UPLOAD_QUEUE_CAPACITY: usize = 8;
const MAX_CONCURRENT_UPLOADS: usize = 4;

/// Receives only binary frames. The separate queue keeps disk and upload
/// backpressure away from workspace operations and subscriptions.
pub(super) async fn requests(
    mut read: mpsc::Receiver<Bytes>,
    outgoing: mpsc::Sender<Message>,
    server: &Arc<Server>,
    ctx: &CallCtx,
) -> Result<()> {
    let mut upload_jobs = JoinSet::new();
    let mut jobs = JoinSet::new();
    let mut uploads: HashMap<u64, mpsc::Sender<UploadOp>> = HashMap::new();
    loop {
        tokio::select! {
            _ = jobs.join_next(), if !jobs.is_empty() => {},
            _ = upload_jobs.join_next(), if !upload_jobs.is_empty() => {
                uploads.retain(|_, sender| !sender.is_closed());
            },
            frame = read.recv() => {
                let Some(bytes) = frame else { break };
                let (request, payload) = match decode_content_frame_offset::<ContentRequest>(&bytes) {
                    Ok((req, payload_start)) => (req, bytes.slice(payload_start..)),
                    Err(error) => {
                        send_error(&outgoing, 0, &Error::from(error)).await?;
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
                            &mut uploads, &mut upload_jobs, server, ctx, &outgoing, upload, op,
                        ).await?;
                        continue;
                    }
                    Err(request) => request,
                };
                while jobs.try_join_next().is_some() {}
                if jobs.len() >= MAX_CONTENT_REQUESTS {
                    send_error(
                        &outgoing,
                        request.id(),
                        &Error::unavailable("too many content requests in flight"),
                    )
                    .await?;
                    continue;
                }
                let server = Arc::clone(server);
                let outgoing = outgoing.clone();
                jobs.spawn(async move {
                    if let Err(error) = handle_request(&server, &outgoing, request).await {
                        tracing::debug!(error = &error as &dyn std::error::Error, "content request ended");
                    }
                });
            }
        }
    }
    Ok(())
}

const fn request_scope(request: &ContentRequest) -> (MethodScope, &'static str) {
    let attachment = MethodScope::OPERATOR;
    let stage = attachment.union(MethodScope::PEER);
    match request {
        ContentRequest::GetAttachment { .. } => (attachment, "content.getAttachment"),
        ContentRequest::GetFile { .. } => (MethodScope::OPERATOR, "content.getFile"),
        ContentRequest::GetEntry { .. } => {
            (attachment.union(MethodScope::PEER), "content.getEntry")
        }
        ContentRequest::GetRequest { .. } => {
            (attachment.union(MethodScope::PEER), "content.getRequest")
        }
        ContentRequest::UploadChunk { .. } => (stage, "content.uploadChunk"),
        ContentRequest::UploadStage { .. } => (stage, "content.uploadStage"),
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
                .await
                .map(|(chunk, total, mime)| (chunk, total, mime, None));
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
                .await
                .map(|(chunk, total, mime, rev)| (chunk, total, mime, Some(rev)));
            send_chunk_reply(outgoing, id, offset, reply).await?;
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
                .await
                .map(|(chunk, total, rev)| (chunk, total, Some(rev)));
            send_json_chunk_reply(outgoing, id, offset, reply).await?;
        }
        ContentRequest::GetRequest {
            id,
            thread,
            request,
            offset,
            len,
        } => {
            let reply = request_chunk(server, thread, request, offset, clamp_chunk_len(len))
                .await
                .map(|(chunk, total)| (chunk, total, None));
            send_json_chunk_reply(outgoing, id, offset, reply).await?;
        }
        ContentRequest::UploadChunk { .. }
        | ContentRequest::UploadStage { .. }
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
        expected_size: u64,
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
                expected_size,
                name,
                mime,
            } => (
                upload,
                Self::Finish {
                    id,
                    expected_size,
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
    let (sender, receiver) = mpsc::channel(UPLOAD_QUEUE_CAPACITY);
    let server = Arc::clone(server);
    let principal = ctx.principal.key();
    let outgoing = outgoing.clone();
    jobs.spawn(async move {
        if let Err(error) = run_upload(&server, &principal, &outgoing, upload, op, receiver).await {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "content upload ended"
            );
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
                expected_size,
                name,
                mime,
            }) => {
                let reply = async {
                    let info = viz_protocol::BlobInfo {
                        reference: viz_protocol::BlobRef {
                            blob: "0".repeat(64).try_into().map_err(Error::corrupt)?,
                            name,
                            mime,
                        },
                        size: expected_size,
                    };
                    let header = ContentResponse::Uploaded { id, info };
                    encode_content_frame(&header, &[]).map_err(|_| {
                        Error::invalid("upload metadata exceeds content header budget")
                    })?;
                    let ContentResponse::Uploaded { info, .. } = header else {
                        unreachable!()
                    };
                    server
                        .workspace
                        .stage_committed_blob(
                            principal,
                            info.reference.name,
                            info.reference.mime,
                            staged,
                            expected_size,
                        )
                        .await
                }
                .await;
                return send_uploaded_reply(outgoing, id, reply).await;
            }
            Some(UploadOp::Abort { id }) => {
                drop(staged);
                return send_upload_ack(outgoing, id, upload, 0).await;
            }
            None => return Ok(()),
        }
        next = tokio::time::timeout(std::time::Duration::from_secs(60), inbox.recv())
            .await
            .ok()
            .flatten();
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

/// Reads a request body from the local workspace, or proxies it to the
/// environment that owns the child thread. Proxying keeps a remote child's
/// question readable over the parent's content plane, where the client is
/// already connected.
async fn request_chunk(
    server: &Server,
    thread: ThreadId,
    request: HarnessRequestId,
    offset: u64,
    len: usize,
) -> std::result::Result<(Vec<u8>, u64), Error> {
    if let Some(chunk) = server
        .workspace
        .read_request_chunk_optional(thread, request, offset, len)
        .await?
    {
        return Ok(chunk);
    }
    let environment = server
        .workspace
        .child_environment(thread)
        .await?
        .ok_or_else(|| Error::not_found(format!("no request {request} in thread {thread}")))?;
    if environment == server.environment {
        return Err(Error::not_found(format!(
            "no request {request} in thread {thread}"
        )));
    }
    let body = server
        .peers
        .request_body(&environment, thread, request)
        .await?;
    let bytes = serde_json::to_vec(&body)?;
    let total = bytes.len() as u64;
    if offset > total {
        return Err(Error::invalid("request body offset is past end of row"));
    }
    let from = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let through = from.saturating_add(len).min(bytes.len());
    Ok((bytes[from..through].to_vec(), total))
}

async fn send_json_chunk_reply(
    outgoing: &mpsc::Sender<Message>,
    id: u64,
    offset: u64,
    reply: Result<(Vec<u8>, u64, Option<u64>), Error>,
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
                    rev,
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
    reply: Result<(Vec<u8>, u64, String, Option<u64>), Error>,
) -> Result<()> {
    match reply {
        Ok((chunk, total_size, mime, rev)) => {
            let eof = offset.saturating_add(chunk.len() as u64) >= total_size;
            send_frame(
                outgoing,
                &ContentResponse::Chunk {
                    id,
                    total_size,
                    mime,
                    rev,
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
            message: viz_rpc::report(error),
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
    let bytes = match encode_content_frame(header, payload) {
        Ok(bytes) => bytes,
        Err(_) => encode_content_frame(
            &ContentResponse::Error {
                id: header.id(),
                code: viz_protocol::rpc::ErrorCode::INTERNAL,
                message: "content reply exceeds frame budget".to_owned(),
            },
            &[],
        )?,
    };
    outgoing.send(Message::Binary(bytes.into())).await?;
    Ok(())
}
