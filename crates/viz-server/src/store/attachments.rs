//! Attachment validation and storage: payloads are checked in memory and
//! written only inside the transaction that references them.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};
use sqlx::SqliteConnection;
use viz_protocol::{AttachmentInput, AttachmentRef, MAX_ATTACHMENT_BYTES, ThreadId};

use super::{Store, StoreError};

/// Validated raw attachment contents, before or after storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAttachment {
    pub digest: String,
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
}

impl Store {
    /// Decodes and validates an attachment batch before any thread exists.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when a payload is invalid base64 or
    /// exceeds [`MAX_ATTACHMENT_BYTES`].
    pub fn validate_attachments(
        inputs: &[AttachmentInput],
    ) -> Result<Vec<StoredAttachment>, StoreError> {
        inputs
            .iter()
            .map(|input| {
                if input.data_base64.len() > max_attachment_encoded_bytes() {
                    return Err(attachment_too_large());
                }
                let bytes = STANDARD.decode(&input.data_base64).map_err(|error| {
                    StoreError::Invalid(format!("invalid attachment base64: {error}"))
                })?;
                let size = u64::try_from(bytes.len())
                    .map_err(|_error| StoreError::Invalid("attachment size overflow".to_owned()))?;
                if size > MAX_ATTACHMENT_BYTES {
                    return Err(attachment_too_large());
                }
                Ok(StoredAttachment {
                    digest: hex::encode(Sha256::digest(&bytes)),
                    name: input.name.clone(),
                    mime: input.mime.clone(),
                    data: bytes,
                })
            })
            .collect()
    }
}

/// Stores a validated attachment batch for a thread and returns their
/// content references. The first metadata stored for a digest wins.
pub(super) async fn put_attachments_conn(
    conn: &mut SqliteConnection,
    thread_id: ThreadId,
    attachments: &[StoredAttachment],
) -> Result<Vec<AttachmentRef>, StoreError> {
    let mut references = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let _ = sqlx::query!(
            "INSERT OR IGNORE INTO attachments (thread_id, digest, mime, name, data)
             VALUES (?, ?, ?, ?, ?)",
            thread_id.as_str(),
            &attachment.digest,
            &attachment.mime,
            &attachment.name,
            &attachment.data
        )
        .execute(&mut *conn)
        .await?;
        let row = sqlx::query_as!(
            AttachmentRefRow,
            "SELECT mime, name, length(data) AS \"size!: i64\" FROM attachments
             WHERE thread_id = ? AND digest = ?",
            thread_id.as_str(),
            &attachment.digest
        )
        .fetch_one(&mut *conn)
        .await?;
        references.push(AttachmentRef {
            digest: attachment.digest.clone(),
            name: row.name,
            mime: row.mime,
            size: u64::try_from(row.size)
                .map_err(|_error| StoreError::Corrupt("attachment size is negative".to_owned()))?,
        });
    }
    Ok(references)
}

fn attachment_too_large() -> StoreError {
    StoreError::Invalid(format!(
        "attachment exceeds {MAX_ATTACHMENT_BYTES}-byte limit"
    ))
}

fn max_attachment_encoded_bytes() -> usize {
    usize::try_from(MAX_ATTACHMENT_BYTES).map_or(usize::MAX, |bytes| bytes.div_ceil(3) * 4)
}

#[derive(Debug)]
struct AttachmentRefRow {
    mime: String,
    name: String,
    size: i64,
}
