//! Attachment blob staging, principal-scoped claim authorization, thread
//! membership checks, agent media blob extraction, unified prompt byte
//! budgeting, and read-only harness materialization.

use std::collections::HashSet;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;
use viz_protocol::{
    BlobInfo, BlobRef, Body, ContentKind, LiveTurn, Media, MediaBlob, RunId, ThreadId,
};

use super::{
    Workspace,
    reconcile::{BlobPermit, ResourceLeases},
    store, thumbs,
};
use crate::{
    acp::Output,
    error::Error,
    wire::{PromptAttachment, StoredAttachment},
};

/// Records a blob file that a row is about to reference.
pub(super) fn record_blob(
    db: &Connection,
    id: &str,
    size: u64,
    mime: &str,
    created_at: i64,
) -> Result<(), Error> {
    let size = i64::try_from(size).map_err(|_| too_large())?;
    db.execute(
        "INSERT OR IGNORE INTO blobs (id, size, mime, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![id, size, mime, created_at],
    )?;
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
    let leases = std::sync::Arc::clone(&workspace.leases);
    let principal_key = principal_key.to_owned();
    let (id, kind) = (blob_id.clone(), mime.clone());
    workspace
        .db
        .write(move |tx| {
            record_blob(tx, &id, size, &kind, now)?;
            tx.after(move || {
                leases.mark_client_staged(&principal_key, &id);
                drop(permit);
            });
            Ok(())
        })
        .await?;
    if thumbs::is_raster_image_mime(&mime) {
        let _ = ensure_preview(workspace, &blob_id, &mime, size).await;
    }
    Ok(BlobInfo {
        reference: BlobRef {
            blob: digest(blob_id)?,
            name,
            mime,
        },
        size,
    })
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
    let id = blob_id.to_owned();
    let stored = workspace
        .db
        .read(move |db| {
            Ok(db
                .query_row(
                    "SELECT preview, preview_mime FROM blobs WHERE id = ?1",
                    [id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                        ))
                    },
                )
                .optional()?)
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
    let parent = blob_id.to_owned();
    let (preview, kind) = (preview_id.clone(), rendered.mime.clone());
    let preview_mime = rendered.mime;
    workspace
        .db
        .write(move |tx| {
            record_blob(tx, &preview, preview_size, &kind, now)?;
            tx.execute(
                "UPDATE blobs SET preview = ?2, preview_mime = ?3 WHERE id = ?1",
                params![parent, preview, kind],
            )?;
            Ok(())
        })
        .await?;
    drop(permit);
    Ok(Some((preview_id, preview_mime)))
}

async fn mark_preview_original(workspace: &Workspace, blob_id: &str) -> Result<(), Error> {
    let id = blob_id.to_owned();
    workspace
        .db
        .write(move |tx| {
            tx.execute(
                "UPDATE blobs SET preview = NULL, preview_mime = ?2 WHERE id = ?1",
                params![id, thumbs::PREVIEW_ORIGINAL_SENTINEL],
            )?;
            Ok(())
        })
        .await
}

/// Links each referenced blob and charges it against the prompt attachment
/// budget.
pub(super) fn claim_prompt(
    db: &Connection,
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
            if lookup(db, thread, id)?.is_some() {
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
    claim_staged(db, leases, principal_key, thread, &staged, &stored)?;
    Ok(())
}

/// Authorizes and links content-plane staged blobs and thread-owned stored
/// attachment ids into `thread_attachments` under one unified `TOTAL_LIMIT`
/// prompt byte budget.
fn claim_staged(
    db: &Connection,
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
            || lookup(db, thread, item.blob.as_str())?.is_some();
        if !authorized {
            return Err(Error::invalid(format!(
                "attachment blob {} is not staged by this client or owned by thread {thread}",
                item.blob
            )));
        }
        let size = blob_size(db, item.blob.as_str())?.ok_or_else(|| {
            Error::invalid(format!("attachment blob {} is not stored", item.blob))
        })?;
        let size = usize::try_from(size).map_err(|_| too_large())?;
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        link_attachment(db, thread, item.blob.as_str(), &item.name, &item.mime)?;
        attachments.push(PromptAttachment {
            id: item.blob.to_string(),
            name: item.name.clone(),
            mime: item.mime.clone(),
        });
    }
    for id in stored_ids {
        let info = owned(db, thread, id)?;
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
pub(super) fn link_media_blobs(
    db: &Connection,
    thread: ThreadId,
    items: &[ExtractedMedia],
) -> Result<(), Error> {
    let now = store::now();
    for ExtractedMedia { blob, .. } in items {
        record_blob(db, &blob.id, blob.size, &blob.mime, now)?;
        db.execute(
            "INSERT OR IGNORE INTO thread_attachments (thread, id, blob, name, mime)
             VALUES (?1, ?2, ?2, ?3, ?4)",
            params![
                thread,
                blob.id,
                format!("media-{}", &blob.id[..8]),
                blob.mime
            ],
        )?;
    }
    Ok(())
}

/// Gives `child` the attachments `ids` of `parent`, within one prompt's
/// budget, for a task delegated on this environment.
pub(super) fn share_attachments(
    db: &Connection,
    parent: ThreadId,
    child: ThreadId,
    ids: &[String],
) -> Result<Vec<PromptAttachment>, Error> {
    let mut remaining = TOTAL_LIMIT;
    ids.iter()
        .map(|id| {
            let info = owned(db, parent, id)?;
            let size = usize::try_from(info.size).map_err(|_| too_large())?;
            remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
            link_attachment(
                db,
                child,
                info.reference.blob.as_str(),
                &info.reference.name,
                &info.reference.mime,
            )?;
            Ok(PromptAttachment {
                id: id.clone(),
                name: info.reference.name,
                mime: info.reference.mime,
            })
        })
        .collect()
}

/// The attachments `ids` of `thread`, for staging on another environment.
pub(super) fn attachment_infos(
    db: &Connection,
    thread: ThreadId,
    ids: &[String],
) -> Result<Vec<BlobInfo>, Error> {
    ids.iter().map(|id| owned(db, thread, id)).collect()
}

fn link_attachment(
    db: &Connection,
    thread: ThreadId,
    blob: &str,
    name: &str,
    mime: &str,
) -> Result<(), Error> {
    db.execute(
        "INSERT INTO thread_attachments (thread, id, blob, name, mime) VALUES (?1, ?2, ?2, ?3, ?4)
         ON CONFLICT (thread, id) DO UPDATE SET name = excluded.name, mime = excluded.mime",
        params![thread, blob, name, mime],
    )?;
    Ok(())
}

fn blob_size(db: &Connection, blob: &str) -> Result<Option<u64>, Error> {
    db.prepare_cached("SELECT size FROM blobs WHERE id = ?1")?
        .query_row([blob], |row| row.get::<_, i64>(0))
        .optional()?
        .map(|size| u64::try_from(size).map_err(Error::corrupt))
        .transpose()
}

/// Returns thread-scoped attachment metadata without leaking whether a blob
/// exists on any other thread.
pub(super) fn stat(db: &Connection, thread: ThreadId, id: &str) -> Result<BlobInfo, Error> {
    store::require_thread(db, thread)?;
    lookup(db, thread, id)?.ok_or_else(|| {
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
        .read(move |db| {
            refs.into_iter()
                .map(|item| {
                    let info = owned(db, thread, &item.id)?;
                    Ok((item, info.reference.blob, info.size))
                })
                .collect::<Result<Vec<_>, Error>>()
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

fn owned(db: &Connection, thread: ThreadId, id: &str) -> Result<BlobInfo, Error> {
    lookup(db, thread, id)?.ok_or_else(|| {
        Error::invalid(format!(
            "attachment {id} does not belong to thread {thread}"
        ))
    })
}

fn lookup(db: &Connection, thread: ThreadId, id: &str) -> Result<Option<BlobInfo>, Error> {
    let Some((blob, name, mime, size)) = db
        .prepare_cached(
            "SELECT a.blob, a.name, a.mime, b.size FROM thread_attachments AS a
             JOIN blobs AS b ON b.id = a.blob WHERE a.thread = ?1 AND a.id = ?2",
        )?
        .query_row(params![thread, id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some(BlobInfo {
        reference: BlobRef {
            blob: digest(blob)?,
            name,
            mime,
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
