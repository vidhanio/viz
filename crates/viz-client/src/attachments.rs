//! Reading local files as prompt attachments.

use std::{
    fs::{self, File},
    io::Read as _,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use viz_protocol::AttachmentCapabilities;

use crate::draft::{DraftAttachment, RefId};

/// Explains why `mime` cannot be sent to a thread whose harness advertised
/// `capabilities`, or `None` when the attachment is supported.
#[must_use]
pub fn unsupported_media_reason(
    capabilities: AttachmentCapabilities,
    mime: &str,
) -> Option<&'static str> {
    if mime.starts_with("image/") && !capabilities.images {
        Some("this harness does not support image attachments")
    } else if mime.starts_with("audio/") && !capabilities.audio {
        Some("this harness does not support audio attachments")
    } else {
        None
    }
}

/// Loads one local file as a [`DraftAttachment`] bounded by `max_bytes`.
///
/// # Errors
/// Returns a user-facing error message if the file cannot be read or exceeds
/// `max_bytes`.
fn load_file(path: &Path, max_bytes: usize) -> Result<DraftAttachment, String> {
    let display = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let metadata = fs::metadata(path).map_err(|err| format!("{display}: {err}"))?;
    if !metadata.is_file() {
        return Err(format!("{display}: not a regular file"));
    }
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if metadata.len() > limit {
        return Err(format!("{display}: exceeds attachment size limit"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    File::open(path)
        .map_err(|err| format!("{display}: {err}"))?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("{display}: {err}"))?;
    if bytes.len() > max_bytes {
        return Err(format!("{display}: exceeds attachment size limit"));
    }
    let name = path
        .file_name()
        .ok_or_else(|| format!("{display}: missing file name"))?
        .to_string_lossy()
        .into_owned();
    let mime = detect_mime(path, &bytes);
    Ok(DraftAttachment {
        id: RefId::new(),
        name,
        mime,
        bytes: Bytes::from(bytes),
    })
}

/// Loads a batch of file paths within `remaining_bytes`, returning loaded
/// attachments and any per-file errors.
#[must_use]
pub fn load_files(
    paths: &[PathBuf],
    mut remaining_bytes: usize,
) -> (Vec<DraftAttachment>, Vec<String>) {
    let mut loaded = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        match load_file(path, remaining_bytes) {
            Ok(file) => {
                remaining_bytes = remaining_bytes.saturating_sub(file.bytes.len());
                loaded.push(file);
            }
            Err(error) => errors.push(error),
        }
    }
    (loaded, errors)
}

fn detect_mime(path: &Path, bytes: &[u8]) -> String {
    if let Some(kind) = infer::get(bytes) {
        return kind.mime_type().to_owned();
    }
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string()
}
