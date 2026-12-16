//! Bounded file reads and directory browsing confined to a root directory.

use std::{
    fs::OpenOptions,
    io::{self, Read as _},
    path::{Component, Path, PathBuf},
};

use viz_protocol::{ErrorCode, FileContent, FileEntry, FileEntryKind, RpcError};

const DEFAULT_READ_BYTES: u64 = 512 * 1024;
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BROWSE_ENTRIES: usize = 1000;

struct Resolved {
    relative: PathBuf,
    target: PathBuf,
}

pub async fn read(root: &str, path: &str, max_bytes: Option<u64>) -> Result<FileContent, RpcError> {
    let Resolved { relative, target } = resolve(root, path).await?;
    if relative.as_os_str().is_empty() {
        return Err(RpcError::invalid_input("path must name a file"));
    }
    let display = relative.to_string_lossy().into_owned();
    let limit = max_bytes.unwrap_or(DEFAULT_READ_BYTES).min(MAX_READ_BYTES);
    tokio::task::spawn_blocking(move || read_file(&target, &display, limit))
        .await
        .map_err(|error| RpcError::internal(format!("file read task failed: {error}")))?
}

/// Lists the entries of a directory beneath `root`, erroring above 1000
/// entries.
pub async fn browse(root: &str, path: Option<&str>) -> Result<Vec<FileEntry>, RpcError> {
    let Resolved { relative, target } = resolve(root, path.unwrap_or("")).await?;
    let mut reader = tokio::fs::read_dir(&target)
        .await
        .map_err(|error| path_error("reading", &target, &error))?;
    let mut entries = Vec::new();
    let mut count = 0_usize;
    while let Some(entry) = reader
        .next_entry()
        .await
        .map_err(|error| path_error("reading", &target, &error))?
    {
        if count == MAX_BROWSE_ENTRIES {
            return Err(RpcError::invalid_input(format!(
                "directory exceeds {MAX_BROWSE_ENTRIES} entries"
            )));
        }
        count += 1;
        let entry_path = entry.path();
        let file_type = entry
            .file_type()
            .await
            .map_err(|error| path_error("inspecting", &entry_path, &error))?;
        let kind = if file_type.is_symlink() {
            FileEntryKind::Symlink
        } else if file_type.is_dir() {
            FileEntryKind::Directory
        } else if file_type.is_file() {
            FileEntryKind::File
        } else {
            continue;
        };
        let size = if kind == FileEntryKind::File {
            entry
                .metadata()
                .await
                .map_err(|error| path_error("inspecting", &entry_path, &error))?
                .len()
        } else {
            0
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = relative.join(&name).to_string_lossy().into_owned();
        entries.push(FileEntry {
            name,
            path,
            kind,
            size,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(entries)
}

/// Normalizes a request path relative to a root, rejecting absolute paths,
/// NUL bytes, and parent-directory escapes.
pub fn relative_path(raw: &str) -> Result<PathBuf, RpcError> {
    let path = Path::new(raw);
    if raw.contains('\0')
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return Err(RpcError::invalid_input(
            "path must be relative and stay inside the root directory",
        ));
    }
    Ok(path.to_path_buf())
}

async fn resolve(root: &str, raw: &str) -> Result<Resolved, RpcError> {
    let path = Path::new(root);
    if root.is_empty() || root.as_bytes().contains(&0) || !path.is_absolute() {
        return Err(RpcError::invalid_input("root must be an absolute path"));
    }
    let canonical_root = tokio::fs::canonicalize(path)
        .await
        .map_err(|error| path_error("accessing root", path, &error))?;
    let relative = relative_path(raw)?;
    let joined = canonical_root.join(&relative);
    let target = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|error| path_error("accessing", &joined, &error))?;
    if !target.starts_with(&canonical_root) {
        return Err(RpcError::invalid_input(format!(
            "{} escapes the root directory",
            relative.display()
        )));
    }
    Ok(Resolved { relative, target })
}

fn read_file(target: &Path, display: &str, limit: u64) -> Result<FileContent, RpcError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let file = options
        .open(target)
        .map_err(|error| path_error("opening", target, &error))?;
    if !file
        .metadata()
        .map_err(|error| path_error("inspecting", target, &error))?
        .is_file()
    {
        return Err(RpcError::invalid_input(format!(
            "{} is not a regular file",
            target.display()
        )));
    }
    let limit_bytes = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut bytes = Vec::new();
    file.take(limit_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| path_error("reading", target, &error))?;
    let truncated = bytes.len() > limit_bytes;
    bytes.truncate(limit_bytes);
    if let Err(error) = std::str::from_utf8(&bytes) {
        if !truncated || error.error_len().is_some() {
            return Err(RpcError::invalid_input(format!(
                "{} is not valid UTF-8 text",
                target.display()
            )));
        }
        bytes.truncate(error.valid_up_to());
    }
    let content = String::from_utf8(bytes)
        .map_err(|source| RpcError::internal(format!("UTF-8 prefix: {source}")))?;
    Ok(FileContent {
        path: display.to_owned(),
        content,
        truncated,
    })
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "io::ErrorKind is non-exhaustive; every other kind is internal"
)]
pub fn path_error(action: &str, path: &Path, error: &io::Error) -> RpcError {
    let code = match error.kind() {
        io::ErrorKind::NotFound => ErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => ErrorCode::Unavailable,
        io::ErrorKind::NotADirectory => ErrorCode::InvalidInput,
        _ => ErrorCode::Internal,
    };
    RpcError::new(code, format!("{action} {}: {error}", path.display()))
}

/// Requires `path` to name an existing directory.
///
/// # Errors
/// Returns an RPC error when metadata cannot be read or it is not a directory.
pub async fn require_directory(path: &Path) -> Result<(), RpcError> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| path_error("accessing", path, &error))?;
    if metadata.is_dir() {
        Ok(())
    } else {
        Err(RpcError::invalid_input(format!(
            "{} is not a directory",
            path.display()
        )))
    }
}
