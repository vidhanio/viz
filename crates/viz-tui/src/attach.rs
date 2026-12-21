//! Pure helpers for pending draft attachment metadata, path expansion,
//! MIME detection, and size formatting.

use std::path::{Path, PathBuf};

use viz_app::protocol::AttachmentInput;

/// Display metadata for one pending draft attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentMeta {
    /// Original file name.
    pub name: String,
    /// Detected or guessed MIME media type.
    pub mime: String,
    /// Approximate decoded byte length without decoding the base64 payload.
    pub size: u64,
}

impl AttachmentMeta {
    /// Builds metadata from a draft attachment input.
    #[must_use]
    pub fn from_input(input: &AttachmentInput) -> Self {
        Self {
            name: input.name.clone(),
            mime: input.mime.clone(),
            size: encoded_payload_len(&input.data_base64),
        }
    }
}

/// Decoded byte length of standard base64 payload text.
#[must_use]
pub fn encoded_payload_len(data_base64: &str) -> u64 {
    let compact = data_base64.trim_end_matches('=');
    let len = u64::try_from(compact.len()).unwrap_or(u64::MAX);
    let full = (len / 4).saturating_mul(3);
    full.saturating_add(match len % 4 {
        2 => 1,
        3 => 2,
        _ => 0,
    })
}

/// Expands `~` / `~/…` against `home` and resolves relative paths against
/// `cwd`; absolute paths pass through unchanged.
#[must_use]
pub fn resolve_path(raw: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let raw = raw.trim();
    if raw == "~"
        && let Some(home) = home
    {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home
    {
        return home.join(rest);
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Detects a MIME type from magic bytes first, then the path extension,
/// falling back to `application/octet-stream`.
#[must_use]
pub fn detect_mime(bytes: &[u8], path: &Path) -> String {
    if let Some(kind) = infer::get(bytes) {
        return kind.mime_type().to_owned();
    }
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_owned()
}

/// Compact human-readable byte size such as `128 B`, `12 KB`, or `1.5 MB`.
#[must_use]
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    if bytes < KB {
        return format!("{bytes} B");
    }
    let (divisor, unit) = if bytes < MB { (KB, "KB") } else { (MB, "MB") };
    let tenths = bytes.saturating_mul(10).saturating_add(divisor / 2) / divisor;
    if tenths.is_multiple_of(10) {
        format!("{} {unit}", tenths / 10)
    } else {
        format!("{}.{} {unit}", tenths / 10, tenths % 10)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use base64::Engine as _;
    use viz_app::protocol::AttachmentInput;

    use super::{AttachmentMeta, detect_mime, encoded_payload_len, format_size, resolve_path};

    #[test]
    fn resolves_tilde_and_relative_paths() {
        let cwd = Path::new("/work/repo");
        let home = Path::new("/home/viz");
        assert_eq!(
            resolve_path("~/shot.png", cwd, Some(home)),
            Path::new("/home/viz/shot.png")
        );
        assert_eq!(resolve_path("~", cwd, Some(home)), home);
        assert_eq!(
            resolve_path("src/lib.rs", cwd, Some(home)),
            Path::new("/work/repo/src/lib.rs")
        );
        assert_eq!(
            resolve_path("/tmp/a.txt", cwd, Some(home)),
            Path::new("/tmp/a.txt")
        );
        assert_eq!(
            resolve_path("~/shot.png", cwd, None),
            Path::new("/work/repo/~/shot.png")
        );
    }

    #[test]
    fn formats_sizes_and_reads_base64_lengths() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(128), "128 B");
        assert_eq!(format_size(1024), "1 KB");
        assert_eq!(format_size(12 * 1024), "12 KB");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(10 * 1024 * 1024), "10 MB");
        let payload = base64::engine::general_purpose::STANDARD.encode(b"hello");
        assert_eq!(encoded_payload_len(&payload), 5);
        assert_eq!(encoded_payload_len("YQ=="), 1);
        assert_eq!(encoded_payload_len("YWI="), 2);
        assert_eq!(encoded_payload_len(""), 0);
    }

    #[test]
    fn detects_mime_from_magic_then_extension_then_fallback() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        assert_eq!(detect_mime(&png, Path::new("image.bin")), "image/png");
        assert_eq!(
            detect_mime(b"plain text", Path::new("notes.txt")),
            "text/plain"
        );
        assert_eq!(
            detect_mime(b"plain text", Path::new("unknown")),
            "application/octet-stream"
        );
    }

    #[test]
    fn attachment_meta_uses_name_mime_and_decoded_length() {
        let input = AttachmentInput {
            name: "notes.txt".into(),
            mime: "text/plain".into(),
            data_base64: "aGVsbG8=".into(),
        };
        assert_eq!(
            AttachmentMeta::from_input(&input),
            AttachmentMeta {
                name: "notes.txt".into(),
                mime: "text/plain".into(),
                size: 5,
            }
        );
    }
}
