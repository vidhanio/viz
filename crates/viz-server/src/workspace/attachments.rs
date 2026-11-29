//! Attachment blob staging, principal-scoped claim authorization, thread
//! membership checks, agent media blob extraction, unified prompt byte
//! budgeting, and read-only harness materialization.

use std::collections::HashSet;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use toasty::{Executor, Model};
use viz_protocol::{
    BlobInfo, BlobRef, Body, ContentKind, LiveTurn, Media, MediaBlob, RunId, ThreadId,
    peer::PeerAttachment,
};

use super::{
    Workspace,
    reconcile::{BlobPermit, ResourceLeases, StoredBlobRelease},
    store::{self, StoredThread},
    thumbs,
};
use crate::{
    acp::Output,
    error::Error,
    wire::{PromptAttachment, StoredAttachment},
};

#[derive(Debug, Model)]
#[table = "blobs"]
pub(super) struct StoredBlob {
    #[key]
    id: String,
    size: i64,
    mime: String,
    created_at: i64,
    preview: Option<String>,
    preview_mime: Option<String>,
}

#[derive(Debug, Model)]
#[table = "thread_attachments"]
#[key(thread, id)]
pub(super) struct StoredThreadAttachment {
    thread: Vec<u8>,
    id: String,
    blob: String,
    name: String,
    mime: String,
}

pub(super) async fn record_blob(
    db: &mut dyn Executor,
    id: String,
    size: u64,
    mime: String,
    created_at: i64,
) -> Result<(), Error> {
    let size = i64::try_from(size).map_err(|_| too_large())?;
    StoredBlob::upsert_by_id(id)
        .on_create(|create| create.size(size).mime(mime).created_at(created_at))
        .or_ignore()
        .exec(db)
        .await?;
    Ok(())
}

const TOTAL_LIMIT: usize = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;

/// Agent-emitted binary media already persisted in [`super::blobs::BlobStore`]
/// outside SQLite, holding GC-blocking permits until its `blobs` and
/// `thread_attachments` rows commit.
#[derive(Debug)]
pub(super) struct ExtractedMedia {
    blob: MediaBlob,
    _permit: BlobPermit,
}

/// Records a disk-streamed upload from `ContentRequest::UploadStage` in
/// `blobs`, pre-renders a compact 1024 px preview blob for large raster images,
/// and grants `principal_key` a temporary stage lease so a subsequent
/// `thread.launch`, `thread.send`, or `task.delegate` can claim the blob
/// without re-sending bytes.
pub(super) async fn stage_committed(
    workspace: &Workspace,
    principal_key: &str,
    name: String,
    mime: String,
    blob_id: String,
    size: u64,
    permit: BlobPermit,
) -> Result<BlobInfo, Error> {
    let now = store::now();
    let blob_for_write = blob_id.clone();
    let mime_for_write = mime.clone();
    let committed = workspace
        .db
        .orm_write_tx(move |tx| {
            Box::pin(
                async move { record_blob(tx, blob_for_write, size, mime_for_write, now).await },
            )
        })
        .await;
    release_failed_upload(workspace, &blob_id, committed).await?;
    workspace.leases.mark_client_staged(principal_key, &blob_id);
    if thumbs::is_raster_image_mime(&mime) {
        let _ = ensure_preview(workspace, &blob_id, &mime, size).await;
    }
    drop(permit);
    Ok(BlobInfo {
        reference: BlobRef {
            blob: digest(blob_id)?,
            name,
            mime,
        },
        size,
    })
}

/// A failed upload commit can leave an adopted file without metadata.
async fn release_failed_upload(
    workspace: &Workspace,
    blob: &str,
    committed: Result<(), Error>,
) -> Result<(), Error> {
    if let Err(error) = committed {
        let id = blob.to_owned();
        let released = workspace
            .db
            .orm_write_tx(move |tx| {
                Box::pin(async move {
                    if StoredBlob::filter_by_id(&id).count().exec(tx).await? == 0 {
                        StoredBlobRelease::upsert_by_id(id)
                            .or_ignore()
                            .exec(tx)
                            .await?;
                    }
                    Ok(())
                })
            })
            .await;
        if let Err(release_error) = released {
            tracing::warn!(%blob, %release_error, "recording failed upload release");
        }
        return Err(error);
    }
    Ok(())
}

/// Ensures a persisted 1024 px preview blob exists for oversized raster
/// attachments, returning `Ok(Some((preview_blob_id, preview_mime)))` when a
/// downscaled blob should be served or `Ok(None)` when the original blob
/// already fits (or is non-raster) and should be served directly via
/// `read_range`.
pub(super) async fn ensure_preview(
    workspace: &Workspace,
    blob_id: &str,
    original_mime: &str,
    size: u64,
) -> Result<Option<(String, String)>, Error> {
    if !thumbs::is_raster_image_mime(original_mime) {
        return Ok(None);
    }
    let id_for_read = blob_id.to_owned();
    let stored = workspace
        .db
        .orm_read(move |db| {
            Box::pin(async move {
                {
                    let fields = StoredBlob::fields();
                    Ok(StoredBlob::filter_by_id(id_for_read)
                        .select((fields.preview(), fields.preview_mime()))
                        .first()
                        .exec(db)
                        .await?)
                }
            })
        })
        .await?;
    if let Some((preview, preview_mime)) = stored {
        if preview_mime.as_deref() == Some(thumbs::PREVIEW_ORIGINAL_SENTINEL) {
            return Ok(None);
        }
        if let (Some(preview), Some(preview_mime)) = (preview, preview_mime) {
            return Ok(Some((preview, preview_mime)));
        }
    }
    let (header, _) = workspace
        .blobs
        .read_range(blob_id, 0, thumbs::HEADER_PROBE_BYTES)
        .await?;
    if let Some((width, height)) = thumbs::probe_dimensions(&header)
        && width <= thumbs::ATTACHMENT_PREVIEW_PX
        && height <= thumbs::ATTACHMENT_PREVIEW_PX
    {
        mark_preview_original(workspace, blob_id).await?;
        return Ok(None);
    }
    let raw = workspace
        .blobs
        .read(blob_id, size.min(TOTAL_LIMIT as u64))
        .await?;
    let mime_owned = original_mime.to_owned();
    let rendered = tokio::task::spawn_blocking(move || {
        thumbs::render_if_larger(&mime_owned, &raw, thumbs::ATTACHMENT_PREVIEW_PX)
    })
    .await
    .map_err(|error| Error::unavailable(format!("thumbnail worker failed: {error}")))??;
    let Some(rendered) = rendered else {
        mark_preview_original(workspace, blob_id).await?;
        return Ok(None);
    };
    let (preview_id, preview_size, permit) = workspace.blobs.put(rendered.bytes).await?;
    let now = store::now();
    let parent_id = blob_id.to_owned();
    let preview_for_tx = preview_id.clone();
    let preview_mime = rendered.mime.clone();
    let preview_mime_tx = preview_mime.clone();
    workspace
        .db
        .orm_write_tx(move |tx| {
            Box::pin(async move {
                record_blob(
                    tx,
                    preview_for_tx.clone(),
                    preview_size,
                    preview_mime_tx.clone(),
                    now,
                )
                .await?;
                StoredBlob::filter_by_id(parent_id)
                    .update()
                    .preview(Some(preview_for_tx))
                    .preview_mime(Some(preview_mime_tx))
                    .exec(tx)
                    .await?;
                Ok(())
            })
        })
        .await?;
    drop(permit);
    Ok(Some((preview_id, preview_mime)))
}

async fn mark_preview_original(workspace: &Workspace, blob_id: &str) -> Result<(), Error> {
    let id = blob_id.to_owned();
    workspace
        .db
        .orm_write(async move |mut db| {
            StoredBlob::filter_by_id(id)
                .update()
                .preview(None::<String>)
                .preview_mime(Some(thumbs::PREVIEW_ORIGINAL_SENTINEL.to_owned()))
                .exec(&mut db)
                .await?;
            Ok(())
        })
        .await
}

/// Links each referenced blob and charges it against the prompt attachment
/// budget.
pub(super) async fn claim_prompt(
    db: &mut dyn Executor,
    leases: &ResourceLeases,
    principal_key: &str,
    thread: ThreadId,
    prompt: &viz_protocol::Prompt,
) -> Result<(), Error> {
    let mut seen = HashSet::new();
    let mut staged = Vec::new();
    let mut stored = Vec::new();
    for anchor in prompt.anchors() {
        if let viz_protocol::PromptRef::Attachment { id, name, mime } = anchor.target
            && seen.insert(anchor.index)
        {
            validate_name(name)?;
            if lookup(db, thread, id).await?.is_some() {
                stored.push(id.clone());
            } else {
                staged.push(BlobRef {
                    blob: digest(id.clone())?,
                    name: name.clone(),
                    mime: mime.clone(),
                });
            }
        }
    }
    if seen.len() != prompt.attachments().count() {
        return Err(Error::invalid("each attachment needs an inline reference"));
    }
    claim_staged(db, leases, principal_key, thread, &staged, &stored).await?;
    Ok(())
}

/// Authorizes and links content-plane staged blobs and thread-owned stored
/// attachment ids into `thread_attachments` under one unified `TOTAL_LIMIT`
/// prompt byte budget.
async fn claim_staged(
    db: &mut dyn Executor,
    leases: &ResourceLeases,
    principal_key: &str,
    thread: ThreadId,
    staged: &[BlobRef],
    stored_ids: &[String],
) -> Result<Vec<PromptAttachment>, Error> {
    let mut remaining = TOTAL_LIMIT;
    let mut attachments = Vec::with_capacity(staged.len() + stored_ids.len());
    for item in staged {
        validate_name(&item.name)?;
        let authorized = leases.has_client_stage(principal_key, item.blob.as_str())
            || lookup(db, thread, item.blob.as_str()).await?.is_some();
        if !authorized {
            return Err(Error::invalid(format!(
                "attachment blob {} is not staged by this client or owned by thread {thread}",
                item.blob
            )));
        }
        let stored_size = StoredBlob::filter_by_id(item.blob.as_str())
            .select(StoredBlob::fields().size())
            .first()
            .exec(db)
            .await?
            .ok_or_else(|| {
                Error::invalid(format!("attachment blob {} is not stored", item.blob))
            })?;
        let size = usize::try_from(stored_size).map_err(|_| too_large())?;
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        link_attachment(
            db,
            thread,
            item.blob.to_string(),
            item.name.clone(),
            item.mime.clone(),
        )
        .await?;
        attachments.push(PromptAttachment {
            id: item.blob.to_string(),
            name: item.name.clone(),
            mime: item.mime.clone(),
        });
    }
    for id in stored_ids {
        let info = owned(db, thread, id).await?;
        let size = usize::try_from(info.size).map_err(|_| too_large())?;
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        attachments.push(PromptAttachment {
            id: id.clone(),
            name: info.reference.name,
            mime: info.reference.mime,
        });
    }
    Ok(attachments)
}

/// Extracts inline base64 payloads from agent-emitted [`Body::Media`] blocks
/// into [`super::blobs::BlobStore`], replacing the inline bytes with a
/// [`MediaBlob`] reference before entries are persisted or broadcast.
pub(super) async fn extract_media_blobs(
    workspace: &Workspace,
    entries: &mut [Output],
    live: Option<&mut LiveTurn>,
) -> Result<Vec<ExtractedMedia>, Error> {
    let mut extracted = Vec::new();
    for output in entries {
        if let Output::Entry(entry) = output
            && let Body::Media(media) = &mut entry.body
            && let Some(permit) = extract_media(workspace, media).await?
            && let Some(blob) = media_blob(&entry.body)
        {
            extracted.push(ExtractedMedia {
                blob: blob.clone(),
                _permit: permit,
            });
        }
    }
    if let Some(live) = live {
        for entry in &mut live.entries {
            if let Body::Media(media) = &mut entry.body
                && let Some(permit) = extract_media(workspace, media).await?
                && let Some(blob) = media_blob(&entry.body)
            {
                extracted.push(ExtractedMedia {
                    blob: blob.clone(),
                    _permit: permit,
                });
            }
        }
    }
    Ok(extracted)
}

pub(super) fn media_blob(body: &Body) -> Option<&MediaBlob> {
    match body {
        Body::Media(media) => media.blob.as_ref(),
        _ => None,
    }
}

async fn extract_media(
    workspace: &Workspace,
    media: &mut Media,
) -> Result<Option<BlobPermit>, Error> {
    if media.blob.is_some() {
        return Ok(None);
    }
    let (raw_base64, mime) = match media.block.kind {
        ContentKind::Image | ContentKind::Audio => {
            let Some(obj) = media.block.payload.as_object() else {
                return Ok(None);
            };
            let Some(data) = obj
                .get("data")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Ok(None);
            };
            let mime = obj
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned();
            (data.to_owned(), mime)
        }
        ContentKind::Resource => {
            let Some(resource) = media
                .block
                .payload
                .get("resource")
                .and_then(Value::as_object)
            else {
                return Ok(None);
            };
            let Some(data) = resource
                .get("blob")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Ok(None);
            };
            let mime = resource
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned();
            (data.to_owned(), mime)
        }
        ContentKind::Text | ContentKind::ResourceLink | ContentKind::Other => return Ok(None),
    };
    let Ok(bytes) = STANDARD.decode(&raw_base64) else {
        tracing::warn!("skipping invalid base64 payload in agent media block");
        return Ok(None);
    };
    if bytes.len() > TOTAL_LIMIT {
        tracing::warn!(
            size = bytes.len(),
            "dropping oversized inline base64 payload in agent media block"
        );
        strip_inline_media_data(media);
        return Ok(None);
    }
    let (blob_id, size, permit) = workspace.blobs.put(bytes).await?;
    strip_inline_media_data(media);
    media.blob = Some(MediaBlob {
        id: blob_id,
        mime,
        size,
    });
    Ok(Some(permit))
}

fn strip_inline_media_data(media: &mut Media) {
    match media.block.kind {
        ContentKind::Image | ContentKind::Audio => {
            if let Some(obj) = media.block.payload.as_object_mut() {
                obj.remove("data");
            }
        }
        ContentKind::Resource => {
            if let Some(resource) = media
                .block
                .payload
                .get_mut("resource")
                .and_then(Value::as_object_mut)
            {
                resource.remove("blob");
            }
        }
        ContentKind::Text | ContentKind::ResourceLink | ContentKind::Other => {}
    }
}

/// Commits `blobs` and `thread_attachments` membership rows for agent-emitted
/// media extracted by [`extract_media_blobs`].
pub(super) async fn link_media_blobs(
    db: &mut dyn Executor,
    thread: ThreadId,
    items: &[ExtractedMedia],
) -> Result<(), Error> {
    let now = store::now();
    for ExtractedMedia { blob, .. } in items {
        record_blob(db, blob.id.clone(), blob.size, blob.mime.clone(), now).await?;
        StoredThreadAttachment::upsert_by_thread_and_id(
            thread.as_uuid().as_bytes().to_vec(),
            &blob.id,
        )
        .on_create(|create| {
            create
                .blob(&blob.id)
                .name(format!("media-{}", &blob.id[..8]))
                .mime(&blob.mime)
        })
        .or_ignore()
        .exec(db)
        .await?;
    }
    Ok(())
}

pub(super) async fn copy_attachments(
    db: &mut dyn Executor,
    source: ThreadId,
    target: ThreadId,
    ids: impl Iterator<Item = String> + Send,
) -> Result<(), Error> {
    for id in ids {
        if let Some(row) = StoredThreadAttachment::filter_by_thread_and_id(
            source.as_uuid().as_bytes().to_vec(),
            id,
        )
        .first()
        .exec(db)
        .await?
        {
            StoredThreadAttachment::upsert_by_thread_and_id(
                target.as_uuid().as_bytes().to_vec(),
                row.id,
            )
            .on_create(|create| create.blob(row.blob).name(row.name).mime(row.mime))
            .or_ignore()
            .exec(db)
            .await?;
        }
    }
    Ok(())
}

/// Links peer-pushed content-addressed blobs into `thread_attachments` inside
/// `db`, verifying each blob exists in `blobs`, matches its declared size, and
/// stays within the unified prompt byte budget.
pub(super) async fn link_peer(
    db: &mut dyn Executor,
    thread: ThreadId,
    refs: &[PeerAttachment],
) -> Result<Vec<PromptAttachment>, Error> {
    let mut remaining = TOTAL_LIMIT;
    let mut attachments = Vec::with_capacity(refs.len());
    for item in refs {
        validate_name(&item.reference.name)?;
        let stored_size = StoredBlob::filter_by_id(item.reference.blob.as_str())
            .select(StoredBlob::fields().size())
            .first()
            .exec(db)
            .await?
            .ok_or_else(|| {
                Error::unavailable(format!(
                    "blob {} has not been pushed yet",
                    item.reference.blob
                ))
            })?;
        if u64::try_from(stored_size).map_err(Error::corrupt)? != item.size {
            return Err(Error::invalid("peer attachment size mismatch"));
        }
        let size = usize::try_from(stored_size).map_err(|_| too_large())?;
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        link_attachment(
            db,
            thread,
            item.reference.blob.to_string(),
            item.reference.name.clone(),
            item.reference.mime.clone(),
        )
        .await?;
        attachments.push(PromptAttachment {
            id: item.reference.blob.to_string(),
            name: item.reference.name.clone(),
            mime: item.reference.mime.clone(),
        });
    }
    Ok(attachments)
}

async fn link_attachment(
    db: &mut dyn Executor,
    thread: ThreadId,
    blob: String,
    name: String,
    mime: String,
) -> Result<(), Error> {
    let key = thread.as_uuid().as_bytes().to_vec();
    StoredThreadAttachment::upsert_by_thread_and_id(key, &blob)
        .on_create(|create| create.blob(&blob).name(&name).mime(&mime))
        .on_update(|update| update.name(&name).mime(&mime))
        .exec(db)
        .await?;
    Ok(())
}

/// Records a disk-streamed attachment upload directly on `thread`, returning
/// its persisted [`BlobInfo`].
pub(super) async fn store_committed(
    workspace: &Workspace,
    thread: ThreadId,
    name: String,
    mime: String,
    blob_id: String,
    size: u64,
    permit: BlobPermit,
) -> Result<BlobInfo, Error> {
    let now = store::now();
    let blob_for_tx = blob_id.clone();
    let name_for_tx = name.clone();
    let mime_for_tx = mime.clone();
    let committed = workspace
        .db
        .orm_write_tx(move |tx| {
            Box::pin(async move {
                let key = thread.as_uuid().as_bytes().to_vec();
                if StoredThread::filter_by_id(&key).count().exec(tx).await? == 0 {
                    return Err(Error::NoThread(thread));
                }
                record_blob(tx, blob_for_tx.clone(), size, mime_for_tx.clone(), now).await?;
                link_attachment(tx, thread, blob_for_tx, name_for_tx, mime_for_tx).await?;
                Ok(())
            })
        })
        .await;
    release_failed_upload(workspace, &blob_id, committed).await?;
    if thumbs::is_raster_image_mime(&mime) {
        let _ = ensure_preview(workspace, &blob_id, &mime, size).await;
    }
    drop(permit);
    Ok(BlobInfo {
        reference: BlobRef {
            blob: digest(blob_id)?,
            name,
            mime,
        },
        size,
    })
}

/// Converts a parent thread's staged and stored attachments into
/// content-addressed [`PeerAttachment`] references for durable delegation,
/// enforcing the unified prompt byte budget.
pub(super) async fn prepare_delegated(
    workspace: &Workspace,
    principal_key: &str,
    parent: ThreadId,
    refs: Vec<viz_protocol::DelegateAttachment>,
) -> Result<Vec<PeerAttachment>, Error> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let principal_key = principal_key.to_owned();
    let mut uploads = Vec::new();
    let mut stored_ids = Vec::new();
    for attachment in refs {
        match attachment {
            viz_protocol::DelegateAttachment::Staged { reference } => uploads.push(reference),
            viz_protocol::DelegateAttachment::Stored { id } => stored_ids.push(id),
        }
    }
    let leases = std::sync::Arc::clone(&workspace.leases);
    let out = workspace
        .db
        .orm_write_tx(move |tx| {
            Box::pin(async move {
                StoredThread::require(tx, parent).await?;
                let refs = claim_staged(tx, &leases, &principal_key, parent, &uploads, &stored_ids)
                    .await?;
                let mut out = Vec::with_capacity(refs.len());
                for item in refs {
                    let info = owned(tx, parent, &item.id).await?;
                    out.push(PeerAttachment {
                        reference: BlobRef {
                            blob: info.reference.blob,
                            name: item.name,
                            mime: item.mime,
                        },
                        size: info.size,
                    });
                }
                Ok(out)
            })
        })
        .await?;
    Ok(out)
}

/// Returns thread-scoped attachment metadata without leaking whether a blob
/// exists on any other thread.
pub(super) async fn stat(
    db: &mut dyn Executor,
    thread: ThreadId,
    id: &str,
) -> Result<BlobInfo, Error> {
    let key = thread.as_uuid().as_bytes().to_vec();
    if StoredThread::filter_by_id(&key).count().exec(db).await? == 0 {
        return Err(Error::NoThread(thread));
    }
    lookup(db, thread, id).await?.ok_or_else(|| {
        Error::not_found(format!(
            "attachment {id} does not belong to thread {thread}"
        ))
    })
}

/// Materializes isolated read-only copies of a run's attachments on disk for
/// an external ACP harness without holding any SQLite lock during file I/O.
pub(super) async fn materialize(
    workspace: &Workspace,
    thread: ThreadId,
    run: RunId,
    refs: Vec<PromptAttachment>,
) -> Result<Vec<StoredAttachment>, Error> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let _files = workspace.leases.read_blob_files().await;
    let resolved = workspace
        .db
        .orm_snapshot(move |tx| {
            Box::pin(async move {
                {
                    let mut resolved = Vec::with_capacity(refs.len());
                    for item in refs {
                        let info = owned(tx, thread, &item.id).await?;
                        resolved.push((item, info.reference.blob, info.size));
                    }
                    Ok(resolved)
                }
            })
        })
        .await?;
    let parent = workspace.attachment_dir(thread).join(run.to_string());
    let mut written = HashSet::new();
    let mut saved = Vec::with_capacity(resolved.len());
    for (PromptAttachment { id, name, mime }, blob, size) in resolved {
        validate_name(&name)?;
        let directory = parent.join(&id);
        let path = if written.insert((id.clone(), name.clone())) {
            workspace
                .blobs
                .materialize_copy(
                    blob.as_str(),
                    &directory,
                    &name,
                    size.min(TOTAL_LIMIT as u64),
                )
                .await?
        } else {
            directory.join(&name)
        };
        saved.push(StoredAttachment {
            id,
            name,
            mime,
            path,
        });
    }
    Ok(saved)
}

async fn owned(db: &mut dyn Executor, thread: ThreadId, id: &str) -> Result<BlobInfo, Error> {
    lookup(db, thread, id).await?.ok_or_else(|| {
        Error::invalid(format!(
            "attachment {id} does not belong to thread {thread}"
        ))
    })
}

async fn lookup(
    db: &mut dyn Executor,
    thread: ThreadId,
    id: &str,
) -> Result<Option<BlobInfo>, Error> {
    let Some(attachment) =
        StoredThreadAttachment::filter_by_thread_and_id(thread.as_uuid().as_bytes().to_vec(), id)
            .first()
            .exec(db)
            .await?
    else {
        return Ok(None);
    };
    let size = StoredBlob::filter_by_id(&attachment.blob)
        .select(StoredBlob::fields().size())
        .first()
        .exec(db)
        .await?
        .ok_or_else(|| Error::corrupt("thread attachment has no blob"))?;
    Ok(Some(BlobInfo {
        reference: BlobRef {
            blob: digest(attachment.blob)?,
            name: attachment.name,
            mime: attachment.mime,
        },
        size: u64::try_from(size).map_err(Error::corrupt)?,
    }))
}

pub(super) fn validate_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 255
        || name
            .bytes()
            .any(|ch| matches!(ch, b'/' | b'\\' | 0..=31 | 127))
    {
        return Err(Error::invalid("invalid attachment name"));
    }
    Ok(())
}

fn too_large() -> Error {
    Error::invalid("attachments exceed 20 MiB total")
}

fn digest(value: String) -> Result<viz_protocol::BlobDigest, Error> {
    viz_protocol::BlobDigest::try_from(value).map_err(|error| Error::invalid(error.to_string()))
}
