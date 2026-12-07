//! Attachment blob staging, principal-scoped claim authorization, thread
//! membership checks, agent media blob extraction, unified prompt byte
//! budgeting, and read-only harness materialization.

use std::collections::HashSet;

use crate::workspace::StoredId;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use sqlx::SqliteConnection;
use viz_protocol::{
    BlobInfo, BlobRef, Body, ContentKind, LiveTurn, Media, MediaBlob, RunId, ThreadId,
};

use super::{Workspace, blobs::StagedBlob, store};
use crate::{
    acp::Output,
    error::Error,
    wire::{PromptAttachment, StoredAttachment},
};

/// Records a blob file that a row is about to reference.
pub(super) async fn record_blob(
    db: &mut SqliteConnection,
    id: &str,
    size: u64,
    mime: &str,
    created_at: i64,
) -> Result<(), Error> {
    let size = i64::try_from(size).map_err(|_| too_large())?;
    let __sqlx_arg0_0 = id;
    let __sqlx_arg0_1 = size;
    let __sqlx_arg0_2 = mime;
    let __sqlx_arg0_3 = created_at;
    sqlx::query!(
        "INSERT OR IGNORE INTO blobs (id, size, mime, created_at) VALUES (?1, ?2, ?3, ?4)",
        __sqlx_arg0_0,
        __sqlx_arg0_1,
        __sqlx_arg0_2,
        __sqlx_arg0_3,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

const TOTAL_LIMIT: usize = viz_protocol::limits::ATTACHMENT_TOTAL_BYTES;

/// Agent media with a staged file ready to be linked to its thread.
pub(super) struct ExtractedMedia {
    blob: StagedBlob,
    mime: String,
}

/// Links each referenced blob and charges it against the prompt attachment
/// budget.
pub(super) async fn claim_prompt(
    db: &mut SqliteConnection,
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
    claim_staged(db, principal_key, thread, &staged, &stored).await?;
    Ok(())
}

/// Authorizes and links content-plane staged blobs and thread-owned stored
/// attachment ids into `thread_attachments` under one unified `TOTAL_LIMIT`
/// prompt byte budget.
async fn claim_staged(
    db: &mut SqliteConnection,
    principal_key: &str,
    thread: ThreadId,
    staged: &[BlobRef],
    stored_ids: &[String],
) -> Result<Vec<PromptAttachment>, Error> {
    let mut remaining = TOTAL_LIMIT;
    let mut attachments = Vec::with_capacity(staged.len() + stored_ids.len());
    for item in staged {
        validate_name(&item.name)?;
        let __sqlx_arg1_0 = item.blob.as_str();
        let __sqlx_arg1_1 = principal_key;
        let __sqlx_arg1_2 = super::reconcile::stage_cutoff();
        let authorized = sqlx::query!(
            "DELETE FROM blob_stages WHERE blob = ?1 AND principal = ?2 AND ready = 1
               AND created_at >= ?3",
            __sqlx_arg1_0,
            __sqlx_arg1_1,
            __sqlx_arg1_2,
        )
        .execute(&mut *db)
        .await?
        .rows_affected()
            != 0
            || lookup(db, thread, item.blob.as_str()).await?.is_some();
        if !authorized {
            return Err(Error::invalid(format!(
                "attachment blob {} is not staged by this client or owned by thread {thread}",
                item.blob
            )));
        }
        let size = blob_size(db, item.blob.as_str()).await?.ok_or_else(|| {
            Error::invalid(format!("attachment blob {} is not stored", item.blob))
        })?;
        let size = usize::try_from(size).map_err(|_| too_large())?;
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        link_attachment(db, thread, item.blob.as_str(), &item.name, &item.mime).await?;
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
            && let Some(item) = extract_media(workspace, media).await?
        {
            extracted.push(item);
        }
    }
    if let Some(live) = live {
        for entry in &mut live.entries {
            if let Body::Media(media) = &mut entry.body
                && let Some(item) = extract_media(workspace, media).await?
            {
                extracted.push(item);
            }
        }
    }
    Ok(extracted)
}

async fn extract_media(
    workspace: &Workspace,
    media: &mut Media,
) -> Result<Option<ExtractedMedia>, Error> {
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
    let blob = workspace.blobs.put(bytes).await?;
    strip_inline_media_data(media);
    media.blob = Some(MediaBlob {
        id: blob.id.clone(),
        mime: mime.clone(),
        size: blob.size,
    });
    Ok(Some(ExtractedMedia { blob, mime }))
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
    db: &mut SqliteConnection,
    thread: ThreadId,
    items: &[ExtractedMedia],
) -> Result<(), Error> {
    for ExtractedMedia { blob, mime } in items {
        blob.adopt(db, mime).await?;
        let __sqlx_arg2_0 = thread.stored();
        let __sqlx_arg2_1 = blob.id.clone();
        let __sqlx_arg2_2 = format!("media-{}", &blob.id[..8]);
        let __sqlx_arg2_3 = mime;
        sqlx::query!(
            "INSERT OR IGNORE INTO thread_attachments (thread, id, blob, name, mime)
             VALUES (?1, ?2, ?2, ?3, ?4)",
            __sqlx_arg2_0,
            __sqlx_arg2_1,
            __sqlx_arg2_2,
            __sqlx_arg2_3,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Gives `child` the attachments `ids` of `parent`, within one prompt's
/// budget, for a task delegated on this environment.
pub(super) async fn share_attachments(
    db: &mut SqliteConnection,
    parent: ThreadId,
    child: ThreadId,
    ids: &[String],
) -> Result<Vec<PromptAttachment>, Error> {
    let mut remaining = TOTAL_LIMIT;
    let mut attachments = Vec::with_capacity(ids.len());
    for id in ids {
        let info = owned(db, parent, id).await?;
        let size = usize::try_from(info.size).map_err(|_| too_large())?;
        remaining = remaining.checked_sub(size).ok_or_else(too_large)?;
        link_attachment(
            db,
            child,
            info.reference.blob.as_str(),
            &info.reference.name,
            &info.reference.mime,
        )
        .await?;
        attachments.push(PromptAttachment {
            id: id.clone(),
            name: info.reference.name,
            mime: info.reference.mime,
        });
    }
    Ok(attachments)
}

/// The attachments `ids` of `thread`, for staging on another environment.
pub(super) async fn attachment_infos(
    db: &mut SqliteConnection,
    thread: ThreadId,
    ids: &[String],
) -> Result<Vec<BlobInfo>, Error> {
    let mut infos = Vec::with_capacity(ids.len());
    for id in ids {
        infos.push(owned(db, thread, id).await?);
    }
    Ok(infos)
}

async fn link_attachment(
    db: &mut SqliteConnection,
    thread: ThreadId,
    blob: &str,
    name: &str,
    mime: &str,
) -> Result<(), Error> {
    let __sqlx_arg3_0 = thread.stored();
    let __sqlx_arg3_1 = blob;
    let __sqlx_arg3_2 = name;
    let __sqlx_arg3_3 = mime;
    sqlx::query!(
        "INSERT INTO thread_attachments (thread, id, blob, name, mime) VALUES (?1, ?2, ?2, ?3, ?4)
         ON CONFLICT (thread, id) DO UPDATE SET name = excluded.name, mime = excluded.mime",
        __sqlx_arg3_0,
        __sqlx_arg3_1,
        __sqlx_arg3_2,
        __sqlx_arg3_3,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

async fn blob_size(db: &mut SqliteConnection, blob: &str) -> Result<Option<u64>, Error> {
    let size: Option<i64> = sqlx::query_scalar("SELECT size FROM blobs WHERE id = ?1")
        .bind(blob)
        .fetch_optional(db)
        .await?;
    size.map(|size| u64::try_from(size).map_err(Error::corrupt))
        .transpose()
}

/// Returns thread-scoped attachment metadata without leaking whether a blob
/// exists on any other thread.
pub(super) async fn stat(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: &str,
) -> Result<BlobInfo, Error> {
    store::require_thread(db, thread).await?;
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
    let blobs = workspace.blobs.clone();
    let resolved = workspace
        .db
        .read(async move |db| {
            let mut resolved = Vec::with_capacity(refs.len());
            for item in refs {
                let info = owned(db, thread, &item.id).await?;
                let file = blobs.open_file(info.reference.blob.as_str())?;
                resolved.push((item, file, info.size));
            }
            Ok(resolved)
        })
        .await?;
    let parent = workspace.attachment_dir(thread).join(run.to_string());
    let mut written = HashSet::new();
    let mut saved = Vec::with_capacity(resolved.len());
    for (PromptAttachment { id, name, mime }, blob, size) in resolved {
        validate_name(&name)?;
        let directory = parent.join(&id);
        let path = if written.insert((id.clone(), name.clone())) {
            blob.materialize_copy(&directory, &name, size.min(TOTAL_LIMIT as u64))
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

async fn owned(db: &mut SqliteConnection, thread: ThreadId, id: &str) -> Result<BlobInfo, Error> {
    lookup(db, thread, id).await?.ok_or_else(|| {
        Error::invalid(format!(
            "attachment {id} does not belong to thread {thread}"
        ))
    })
}

async fn lookup(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: &str,
) -> Result<Option<BlobInfo>, Error> {
    let __sqlx_arg4_0 = thread.stored();
    let __sqlx_arg4_1 = id;
    let row = sqlx::query!(
        "SELECT a.blob, a.name, a.mime, b.size FROM thread_attachments AS a
         JOIN blobs AS b ON b.id = a.blob WHERE a.thread = ?1 AND a.id = ?2",
        __sqlx_arg4_0,
        __sqlx_arg4_1,
    )
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(BlobInfo {
        reference: BlobRef {
            blob: digest(row.blob)?,
            name: row.name,
            mime: row.mime,
        },
        size: u64::try_from(row.size).map_err(Error::corrupt)?,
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
    Ok(viz_protocol::BlobDigest::try_from(value)?)
}
