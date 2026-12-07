//! Nonblocking regular-file I/O, folder browsing, and raster previews.
//!
//! Files opened for preview or streaming use `O_NONBLOCK | O_NOCTTY` on Unix
//! and verify `fstat` reports a regular file before reading, preventing FIFOs,
//! sockets, or device nodes from blocking worker threads.

use std::{
    collections::HashSet,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, BufRead as _, BufReader, Cursor, Read as _, Seek as _, SeekFrom},
    path::{Component, Path, PathBuf},
};

use image::{
    ImageReader, Limits,
    codecs::{
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType, PngEncoder},
    },
};
use viz_protocol::{
    BrowseFolders, FileBody, FileContent, FolderEntries, FolderEntry, FolderIssue, ReadFile, limits,
};

use super::{Workspace, blobs::BlobFile, projects};
use crate::error::Error;

/// Maximum bytes scanned while skipping lines before or after a requested
/// [`LineWindowSpec`].
const MAX_LINE_SCAN_BYTES: u64 = 16 * 1024 * 1024;

/// Errors returned by server file operations.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FileError {
    /// Path was empty, contained a NUL byte, or was relative without a base
    /// directory.
    #[error("invalid file path: {0}")]
    InvalidPath(&'static str),
    /// Opened descriptor was not a regular file (e.g. directory, FIFO, socket,
    /// or device).
    #[error("path is not a regular file")]
    NotRegularFile,
    /// File exceeded the caller's byte limit.
    #[error("file exceeds {limit}-byte limit")]
    TooLarge {
        /// Maximum permitted byte length.
        limit: u64,
    },
    /// File bytes were not valid UTF-8 text.
    #[error("file is not valid UTF-8 text")]
    InvalidUtf8,
    /// Underlying operating-system I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Resolves a user-supplied file path against an optional base directory.
///
/// Absolute paths and `~`-prefixed paths resolve directly; relative paths join
/// onto `base`.
pub(crate) fn resolve_path(base: Option<&Path>, raw: &str) -> Result<PathBuf, FileError> {
    if raw.is_empty() {
        return Err(FileError::InvalidPath("path is empty"));
    }
    if raw.as_bytes().contains(&0) {
        return Err(FileError::InvalidPath("path contains NUL byte"));
    }
    let path = Path::new(raw);
    let expanded = if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = std::env::var_os("HOME")
    {
        PathBuf::from(home).join(rest)
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        let base = base.ok_or(FileError::InvalidPath(
            "relative path requires a workspace root",
        ))?;
        base.join(path)
    };
    Ok(clean_cur_dir(&expanded))
}

fn clean_cur_dir(path: &Path) -> PathBuf {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            cleaned.push(component.as_os_str());
        }
    }
    if cleaned.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        cleaned
    }
}

/// An opened regular file verified by `fstat`.
pub(crate) struct RegularFile {
    file: File,
    size: u64,
    revision: u64,
}

impl fmt::Debug for RegularFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegularFile")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Parameters for [`RegularFile::read_line_window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineWindowSpec {
    /// 1-based starting line number (`>= 1`).
    pub(crate) start: u32,
    /// Maximum number of lines to return (`>= 1`).
    pub(crate) count: u32,
}

/// Result of reading a bounded line window from a UTF-8 text file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextWindow {
    /// UTF-8 text for the returned lines.
    pub(crate) text: String,
    /// 1-based line number of the first line in `text`.
    pub(crate) start_line: u32,
    /// Number of lines contained in `text`.
    pub(crate) line_count: u32,
    /// Total lines in the file when the window reaches EOF.
    pub(crate) total_lines: Option<u32>,
    /// Whether the returned content excludes part of the file.
    pub(crate) truncated: bool,
    /// Whether more lines exist after the returned window.
    pub(crate) has_more: bool,
    /// File length reported by `fstat` at open time.
    pub(crate) size: u64,
}

impl RegularFile {
    /// Opens an existing regular file with `O_NONBLOCK | O_NOCTTY` on Unix and
    /// verifies `fstat` reports a regular file.
    pub(crate) fn open(path: &Path) -> Result<Self, FileError> {
        let mut options = OpenOptions::new();
        options.read(true);
        apply_nonblock(&mut options);
        let file = options.open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(FileError::NotRegularFile);
        }
        let revision = file_revision(&meta);
        Ok(Self {
            size: meta.len(),
            revision,
            file,
        })
    }

    /// Length of the file in bytes reported by `fstat`.
    #[must_use]
    pub(crate) const fn len(&self) -> u64 {
        self.size
    }

    /// Deterministic fingerprint of this descriptor's `fstat` identity and
    /// timestamps, used to detect mid-transfer replacement or same-size edits.
    #[must_use]
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    /// Reads at most `len` bytes starting at `offset`, returning `(bytes,
    /// total_size)`.
    pub(crate) fn read_range(
        &mut self,
        offset: u64,
        len: usize,
    ) -> Result<(Vec<u8>, u64), FileError> {
        let total = self.size;
        let remaining = usize::try_from(total.saturating_sub(offset))
            .unwrap_or(len)
            .min(len);
        let mut bytes = Vec::with_capacity(remaining);
        if remaining != 0 {
            self.file.seek(SeekFrom::Start(offset))?;
            (&mut self.file)
                .take(remaining as u64)
                .read_to_end(&mut bytes)?;
        }
        self.verify_revision()?;
        Ok((bytes, total))
    }

    /// Reads from an immutable blob descriptor. Unlink changes ctime, but
    /// the opened inode and its contents remain available until close.
    pub(super) fn read_immutable_range(
        &self,
        offset: u64,
        len: usize,
    ) -> io::Result<(Vec<u8>, u64)> {
        use std::os::unix::fs::FileExt as _;
        let count = usize::try_from(self.size.saturating_sub(offset))
            .unwrap_or(len)
            .min(len);
        let mut bytes = vec![0; count];
        self.file.read_exact_at(&mut bytes, offset)?;
        Ok((bytes, self.size))
    }

    fn verify_revision(&self) -> Result<(), FileError> {
        if file_revision(&self.file.metadata()?) != self.revision {
            return Err(io::Error::other("file changed during read").into());
        }
        Ok(())
    }

    /// Reads the entire file, failing with [`FileError::TooLarge`] if it
    /// exceeds `limit` bytes.
    pub(crate) fn read_exact_bounded(mut self, limit: u64) -> Result<Vec<u8>, FileError> {
        if self.size > limit {
            return Err(FileError::TooLarge { limit });
        }
        let mut bytes = Vec::new();
        self.file.seek(SeekFrom::Start(0))?;
        (&mut self.file)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(FileError::TooLarge { limit });
        }
        self.verify_revision()?;
        Ok(bytes)
    }

    /// Reads a 1-based line window, bounding both skipped and returned bytes
    /// and stopping the scan at the end of the requested window or at EOF.
    pub(crate) fn read_line_window(
        self,
        window: LineWindowSpec,
        max_bytes: usize,
    ) -> Result<TextWindow, FileError> {
        let size = self.size;
        let start_line = window.start.max(1);
        let mut reader = BufReader::with_capacity(16 * 1024, self.file);
        let initial = reader.fill_buf()?;
        let initial_truncated = u64::try_from(initial.len()).is_ok_and(|len| size > len);
        if looks_binary(initial, initial_truncated) {
            return Err(FileError::InvalidUtf8);
        }

        let mut scan_budget = MAX_LINE_SCAN_BYTES;
        let (current_line, reached_start) =
            scan_lines(&mut reader, start_line - 1, &mut scan_budget, &[])?;
        if !reached_start {
            return Err(FileError::TooLarge {
                limit: MAX_LINE_SCAN_BYTES,
            });
        }

        if max_bytes == 0 {
            let has_more = !reader.fill_buf()?.is_empty();
            let total_lines = (!has_more).then_some(current_line);
            return Ok(TextWindow {
                text: String::new(),
                start_line,
                line_count: 0,
                total_lines,
                truncated: start_line > 1 || has_more,
                has_more,
                size,
            });
        }

        let CollectedLines {
            bytes: out,
            line_count,
            byte_capped,
            deferred: deferred_line,
        } = collect_lines(
            &mut reader,
            window.count.max(1),
            max_bytes,
            &mut scan_budget,
        )?;
        let has_more = deferred_line || !reader.fill_buf()?.is_empty();
        let total_lines = (!has_more).then_some(current_line.saturating_add(line_count));
        let text = decode_utf8_prefix(&out, byte_capped).ok_or(FileError::InvalidUtf8)?;
        Ok(TextWindow {
            text,
            start_line,
            line_count,
            total_lines,
            truncated: byte_capped || start_line > 1 || has_more,
            has_more,
            size,
        })
    }
}

/// Lines collected for a window, with the flags its caller reports.
struct CollectedLines {
    bytes: Vec<u8>,
    line_count: u32,
    byte_capped: bool,
    deferred: bool,
}

/// Collects at most `limit` lines while bounding both the returned bytes and
/// the bytes scanned to finish an over-long first line.
fn collect_lines(
    reader: &mut BufReader<File>,
    limit: u32,
    max_bytes: usize,
    scan_budget: &mut u64,
) -> Result<CollectedLines, FileError> {
    let mut out = Vec::new();
    let mut line_count = 0;
    let mut byte_capped = false;
    let mut deferred = false;
    while line_count < limit {
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            deferred = !reader.fill_buf()?.is_empty();
            break;
        }
        let before = out.len();
        let read = read_line_bounded(reader, &mut out, remaining.saturating_add(1))?;
        if read == 0 {
            break;
        }
        let tail = utf8_tail(&out[before..])?;
        if read > remaining {
            byte_capped = true;
            if line_count == 0 {
                let complete = out.ends_with(b"\n");
                if !complete {
                    let (_, complete) = scan_lines(reader, 1, scan_budget, tail)?;
                    deferred = !complete;
                }
                out.truncate(max_bytes);
                line_count = 1;
            } else {
                out.truncate(before);
                deferred = true;
            }
            break;
        }
        if !tail.is_empty() {
            return Err(FileError::InvalidUtf8);
        }
        line_count += 1;
    }
    Ok(CollectedLines {
        bytes: out,
        line_count,
        byte_capped,
        deferred,
    })
}

/// Sniffs a MIME type from magic bytes first, falling back to `path`'s
/// extension.
#[must_use]
pub(crate) fn sniff_mime(path: &Path, prefix: &[u8]) -> &'static str {
    if let Some(kind) = infer::get(prefix) {
        return kind.mime_type();
    }
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
}

/// Flushes `dir`'s entries so a rename into it survives a crash.
#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

/// Ensures `path` and its ancestors exist with owner-only (`0700`) permissions
/// on Unix.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Decodes `bytes` as UTF-8, tolerating an incomplete trailing multi-byte
/// character when `truncated` is `true` while still rejecting invalid UTF-8
/// elsewhere.
#[must_use]
fn decode_utf8_prefix(bytes: &[u8], truncated: bool) -> Option<String> {
    match std::str::from_utf8(bytes) {
        Ok(valid) => Some(valid.to_owned()),
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()])
                .ok()
                .map(str::to_owned)
        }
        Err(_) => None,
    }
}

fn looks_binary(prefix: &[u8], truncated: bool) -> bool {
    utf8_tail(prefix).map_or(true, |tail| !truncated && !tail.is_empty())
}

fn read_line_bounded(
    reader: &mut BufReader<File>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut total = 0usize;
    while total < max_bytes {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let budget = max_bytes - total;
        let slice = &available[..available.len().min(budget)];
        if let Some(pos) = slice.iter().position(|&byte| byte == b'\n') {
            let take = pos + 1;
            out.extend_from_slice(&slice[..take]);
            reader.consume(take);
            total += take;
            break;
        }
        let take = slice.len();
        out.extend_from_slice(slice);
        reader.consume(take);
        total += take;
    }
    Ok(total)
}

/// Checks a byte slice and returns its incomplete final UTF-8 character, if
/// any.
fn utf8_tail(bytes: &[u8]) -> Result<&[u8], FileError> {
    if bytes.contains(&0) {
        return Err(FileError::InvalidUtf8);
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => Ok(&[]),
        Err(error) if error.error_len().is_none() => Ok(&bytes[error.valid_up_to()..]),
        Err(_) => Err(FileError::InvalidUtf8),
    }
}

/// Validates skipped bytes without allocating a line buffer. A UTF-8 character
/// can straddle two reader buffers or the cut between a preview and its tail.
fn scan_lines(
    reader: &mut BufReader<File>,
    target: u32,
    budget: &mut u64,
    prefix: &[u8],
) -> Result<(u32, bool), FileError> {
    let mut lines = 0;
    let mut partial = !prefix.is_empty();
    let mut tail = [0; 4];
    let mut tail_len = prefix.len();
    tail[..tail_len].copy_from_slice(prefix);
    while lines < target {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if tail_len == 0 {
                Ok((lines + u32::from(partial), true))
            } else {
                Err(FileError::InvalidUtf8)
            };
        }
        if *budget == 0 {
            return Ok((lines, false));
        }
        let max_take = usize::try_from(*budget)
            .unwrap_or(usize::MAX)
            .min(available.len());
        let mut bytes = &available[..max_take];
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == b'\n' {
                lines += 1;
                if lines == target {
                    bytes = &bytes[..=index];
                    break;
                }
            }
        }
        let consumed = bytes.len();
        partial = !bytes.ends_with(b"\n");
        while tail_len > 0
            && let Some((&byte, rest)) = bytes.split_first()
        {
            tail[tail_len] = byte;
            tail_len = utf8_tail(&tail[..=tail_len])?.len();
            bytes = rest;
        }
        if !bytes.is_empty() {
            let remainder = utf8_tail(bytes)?;
            tail_len = remainder.len();
            tail[..tail_len].copy_from_slice(remainder);
        }
        reader.consume(consumed);
        *budget -= consumed as u64;
    }
    Ok((lines, true))
}

#[cfg(unix)]
fn apply_nonblock(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt as _;

    use rustix::fs::OFlags;

    let flags = OFlags::NONBLOCK | OFlags::NOCTTY;
    options.custom_flags(flags.bits().cast_signed());
}

#[cfg(not(unix))]
fn apply_nonblock(_options: &mut OpenOptions) {}

fn file_revision(meta: &fs::Metadata) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let mix = |mut hash: u64, value: u64| -> u64 {
        for byte in value.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash
    };
    let mut hash = mix(FNV_OFFSET, meta.len());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        hash = mix(hash, meta.dev());
        hash = mix(hash, meta.ino());
        hash = mix(hash, meta.mtime().cast_unsigned());
        hash = mix(hash, meta.mtime_nsec().cast_unsigned());
        hash = mix(hash, meta.ctime().cast_unsigned());
        hash = mix(hash, meta.ctime_nsec().cast_unsigned());
    }
    #[cfg(not(unix))]
    {
        if let Ok(modified) = meta.modified()
            && let Ok(elapsed) = modified.duration_since(std::time::SystemTime::UNIX_EPOCH)
        {
            hash = mix(hash, elapsed.as_secs());
            hash = mix(hash, u64::from(elapsed.subsec_nanos()));
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_path_handles_absolute_and_relative() {
        assert_eq!(
            resolve_path(None, "/tmp/notes.txt").unwrap(),
            PathBuf::from("/tmp/notes.txt")
        );
        assert_eq!(
            resolve_path(Some(Path::new("/work/repo")), "./src/lib.rs").unwrap(),
            PathBuf::from("/work/repo/src/lib.rs")
        );
        assert_eq!(
            resolve_path(Some(Path::new("/work/repo")), "../other/file.rs").unwrap(),
            PathBuf::from("/work/repo/../other/file.rs")
        );
        assert!(matches!(
            resolve_path(None, "src/lib.rs"),
            Err(FileError::InvalidPath(_))
        ));
        assert!(matches!(
            resolve_path(None, ""),
            Err(FileError::InvalidPath(_))
        ));
        assert!(matches!(
            resolve_path(None, "/tmp/bad\0path"),
            Err(FileError::InvalidPath(_))
        ));
    }

    #[test]
    fn regular_file_reads_line_windows_and_rejects_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            RegularFile::open(dir.path()),
            Err(FileError::NotRegularFile)
        ));

        let file_path = dir.path().join("sample.txt");
        fs::write(&file_path, b"one\ntwo\nthree\nfour\n").unwrap();

        let file = RegularFile::open(&file_path).unwrap();
        let window = file
            .read_line_window(LineWindowSpec { start: 2, count: 2 }, 1024)
            .unwrap();
        assert_eq!(window.text, "two\nthree\n");
        assert_eq!(window.start_line, 2);
        assert_eq!(window.line_count, 2);
        assert!(window.has_more);
        assert!(window.truncated);
        assert_eq!(window.total_lines, None);

        let file = RegularFile::open(&file_path).unwrap();
        let tail = file
            .read_line_window(LineWindowSpec { start: 3, count: 5 }, 1024)
            .unwrap();
        assert_eq!(tail.text, "three\nfour\n");
        assert_eq!(tail.total_lines, Some(4));
        assert!(!tail.has_more);
    }

    #[test]
    fn regular_file_detects_binary_and_enforces_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let bin_path = dir.path().join("blob.bin");
        fs::write(&bin_path, [0x00, 0xff, 0x01, 0x02]).unwrap();

        let file = RegularFile::open(&bin_path).unwrap();
        assert!(matches!(
            file.read_line_window(
                LineWindowSpec {
                    start: 1,
                    count: 10
                },
                1024
            ),
            Err(FileError::InvalidUtf8)
        ));

        let file = RegularFile::open(&bin_path).unwrap();
        assert!(matches!(
            file.read_exact_bounded(2),
            Err(FileError::TooLarge { limit: 2 })
        ));
    }
}

impl Workspace {
    #[expect(
        clippy::too_many_lines,
        reason = "the folder listing walks roots, entries, issues, and completion in one response"
    )]
    pub(crate) async fn browse_folders(&self, args: BrowseFolders) -> Result<FolderEntries, Error> {
        let projects: HashSet<_> = self
            .db
            .read(projects::StoredProject::paths)
            .await?
            .into_iter()
            .collect();
        let home = home_dir();
        let base = if let Some(project) = &args.project {
            if !projects.contains(project) {
                return Err(Error::NoProject(project.clone()));
            }
            Path::new(project)
        } else {
            self.default_cwd()
        };
        let raw = args.path.as_deref().unwrap_or_default();
        let requested = expand_path(base, Path::new(raw));
        let (directory, filter) = match tokio::fs::metadata(&requested).await {
            Ok(metadata) if metadata.is_dir() => (requested, None),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !raw.ends_with('/') => {
                let filter = requested
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned);
                let parent = requested.parent().map(Path::to_owned).unwrap_or(requested);
                (parent, filter)
            }
            _ => (requested, None),
        };
        let canonical = tokio::fs::canonicalize(&directory)
            .await
            .unwrap_or(directory);
        let path = projects::path_text(&canonical)?.to_owned();
        let mut response = FolderEntries {
            project: projects.contains(&path),
            path,
            parent: canonical.parent().and_then(Path::to_str).map(str::to_owned),
            home: home.and_then(|path| path.into_os_string().into_string().ok()),
            git: false,
            completion: None,
            entries: Vec::new(),
            issue: None,
        };
        let mut entries = match tokio::fs::read_dir(&canonical).await {
            Ok(entries) => entries,
            Err(error) => {
                response.issue = Some(issue(&error));
                return Ok(response);
            }
        };
        response.git = self.is_git(&canonical).await;
        let prefix = filter.as_deref().unwrap_or_default();
        while let Some(entry) = match entries.next_entry().await {
            Ok(entry) => entry,
            Err(error) => {
                response.issue = Some(issue(&error));
                None
            }
        } {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if (!args.show_hidden && name.starts_with('.'))
                || !name.starts_with(prefix)
                || name == ".git"
            {
                continue;
            }
            let path = entry.path();
            let error = match tokio::fs::metadata(&path).await {
                Ok(metadata) if metadata.is_dir() => None,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    Some(FolderIssue::PermissionDenied)
                }
                _ => continue,
            };
            let path = tokio::fs::canonicalize(&path).await.unwrap_or(path);
            let text = projects::path_text(&path)?.to_owned();
            response.entries.push(FolderEntry {
                project: projects.contains(&text),
                git: error.is_none() && self.is_git(&path).await,
                path: text,
                name,
                issue: error,
            });
        }
        response
            .entries
            .sort_unstable_by(|left, right| left.name.cmp(&right.name));
        if filter.is_some() {
            response.completion = common_completion(&canonical, prefix, &response.entries);
        }
        Ok(response)
    }

    async fn is_git(&self, path: &Path) -> bool {
        viz_git::Repository::discover(path, &self.closing)
            .await
            .is_ok_and(|repo| repo.identity().checkout.is_some())
    }
}

pub(super) fn expand_path(base: &Path, path: &Path) -> PathBuf {
    if let Ok(relative) = path.strip_prefix("~")
        && let Some(home) = home_dir()
    {
        return home.join(relative);
    }
    base.join(path)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "io::ErrorKind is non-exhaustive and every other kind is reported as unavailable"
)]
fn issue(error: &io::Error) -> FolderIssue {
    match error.kind() {
        io::ErrorKind::PermissionDenied => FolderIssue::PermissionDenied,
        io::ErrorKind::NotFound => FolderIssue::NotFound,
        io::ErrorKind::NotADirectory => FolderIssue::NotDirectory,
        _ => FolderIssue::Unavailable,
    }
}

fn common_completion(directory: &Path, typed: &str, entries: &[FolderEntry]) -> Option<String> {
    let first = &entries.first()?.name;
    if entries.len() == 1 {
        return Some(format!("{}/", directory.join(first).to_str()?));
    }
    let last = &entries.last()?.name;
    let count = first
        .chars()
        .zip(last.chars())
        .take_while(|(left, right)| left == right)
        .count();
    let prefix: String = first.chars().take(count).collect();
    (prefix.len() > typed.len())
        .then(|| directory.join(prefix).to_str().map(str::to_owned))
        .flatten()
}

/// A source whose previews are served from the preview store.
pub(super) enum Source<'a> {
    /// A recorded attachment blob.
    Blob {
        /// Content-addressed blob id.
        id: &'a str,
        /// Full size of the source blob.
        size: u64,
        /// MIME media type of the source blob.
        mime: &'a str,
    },
    /// A regular file at a specific revision.
    File {
        /// Resolved file path.
        path: &'a Path,
        /// Revision returned when the caller opened the file.
        revision: u64,
        /// MIME media type sniffed from the file's header.
        mime: &'a str,
    },
}

impl Workspace {
    /// Serves a preview at `max_px`, bounded to `limit` bytes, rendering and
    /// persisting it on the first request for this source and dimension.
    ///
    /// `Ok(None)` means the source is not a raster image or already fits, so
    /// the caller must serve the original bytes.
    pub(super) async fn preview(
        &self,
        source: Source<'_>,
        max_px: u32,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64, String)>, Error> {
        let mime = source.mime();
        if !is_raster_image_mime(mime) {
            return Ok(None);
        }
        let clamped = clamp_px(max_px);
        let key = source_key(&source)?;
        if let Some((preview, preview_mime)) = self.stored_preview(&key, clamped).await? {
            let (bytes, total) = preview.range(0, limit).await?;
            return Ok(Some((bytes, total, preview_mime)));
        }
        let file = if let Source::Blob { id, .. } = source {
            Some(self.blobs.open_blob(id).await?)
        } else {
            None
        };
        let header = Self::source_header(&source, file.as_ref()).await?;
        if fits(&header, clamped) {
            return Ok(None);
        }
        let raw = Self::source_raw(&source, file.as_ref()).await?;
        let Some(rendered) = render(mime, raw, clamped).await? else {
            return Ok(None);
        };
        let (preview, preview_mime) = self.persist(&key, clamped, rendered).await?;
        let (bytes, total) = preview.range(0, limit).await?;
        Ok(Some((bytes, total, preview_mime)))
    }

    async fn stored_preview(
        &self,
        key: &PreviewKey,
        max_px: u32,
    ) -> Result<Option<(BlobFile, String)>, Error> {
        let source_blob = key.blob.clone();
        let source_file = key.file.clone();
        let revision = key.revision;
        let blobs = self.blobs.clone();
        self.db
            .read(async move |db| {
                let source_blob_value = source_blob;
                let source_file_value = source_file;
                let revision_value = revision;
                let max_px_value = i64::from(max_px);
                let found = sqlx::query!(
                    "SELECT blob, mime FROM previews
                     WHERE source_blob IS ?1 AND source_file IS ?2
                       AND revision = ?3 AND max_px = ?4",
                    source_blob_value,
                    source_file_value,
                    revision_value,
                    max_px_value,
                )
                .fetch_optional(&mut *db)
                .await?;
                found
                    .map(|row| Ok((blobs.open_file(&row.blob)?, row.mime)))
                    .transpose()
            })
            .await
    }

    async fn source_header(source: &Source<'_>, file: Option<&BlobFile>) -> Result<Vec<u8>, Error> {
        match source {
            Source::Blob { .. } => {
                let Some(file) = file else {
                    return Err(Error::corrupt("blob preview source has no file"));
                };
                Ok(file.range(0, HEADER_PROBE_BYTES).await?.0)
            }
            Source::File { path, revision, .. } => {
                let path = path.to_path_buf();
                let revision = *revision;
                tokio::task::spawn_blocking(move || -> Result<Vec<u8>, Error> {
                    let mut file = open_at_revision(&path, revision)?;
                    let (header, _) = file
                        .read_range(0, HEADER_PROBE_BYTES)
                        .map_err(Error::file("inspect the image"))?;
                    Ok(header)
                })
                .await
                .map_err(Error::worker("image preview"))?
            }
        }
    }

    async fn source_raw(source: &Source<'_>, file: Option<&BlobFile>) -> Result<Vec<u8>, Error> {
        match source {
            Source::Blob { size, .. } => {
                let Some(file) = file else {
                    return Err(Error::corrupt("blob preview source has no file"));
                };
                file.read((*size).min(limits::ATTACHMENT_TOTAL_BYTES as u64))
                    .await
            }
            Source::File { path, revision, .. } => {
                let path = path.to_path_buf();
                let revision = *revision;
                tokio::task::spawn_blocking(move || -> Result<Vec<u8>, Error> {
                    open_at_revision(&path, revision)?
                        .read_exact_bounded(limits::PREVIEW_IMAGE_BYTES as u64)
                        .map_err(Error::file("read the image"))
                })
                .await
                .map_err(Error::worker("image preview"))?
            }
        }
    }

    async fn persist(
        &self,
        key: &PreviewKey,
        max_px: u32,
        rendered: RenderedPreview,
    ) -> Result<(BlobFile, String), Error> {
        let staged = self.blobs.put(rendered.bytes).await?;
        let preview_mime = rendered.mime;
        let now = super::now();
        let kind = preview_mime;
        let file = self.blobs.open_blob(&staged.id).await?;
        let insert_blob = key.blob.clone();
        let insert_file = key.file.clone();
        let revision = key.revision;
        let mime = self
            .db
            .write(async move |tx| {
                staged.adopt(tx, &kind).await?;
                let insert_blob_value = insert_blob;
                let insert_file_value = insert_file;
                let revision_value_2 = revision;
                let max_px_value_2 = i64::from(max_px);
                let staged_id = staged.id;
                let kind_value = kind.clone();
                let now_value = now;
                sqlx::query!(
                    "INSERT OR IGNORE INTO previews
                     (source_blob, source_file, revision, max_px, blob, mime, created_at)
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7
                     WHERE ?1 IS NULL OR EXISTS (SELECT 1 FROM blobs WHERE id = ?1)",
                    insert_blob_value,
                    insert_file_value,
                    revision_value_2,
                    max_px_value_2,
                    staged_id,
                    kind_value,
                    now_value,
                )
                .execute(&mut **tx)
                .await?;
                Ok(kind)
            })
            .await?;
        Ok((file, mime))
    }
}

impl Source<'_> {
    const fn mime(&self) -> &str {
        match self {
            Self::Blob { mime, .. } | Self::File { mime, .. } => mime,
        }
    }
}

/// The SQLite key identifying a preview source.
struct PreviewKey {
    blob: Option<String>,
    file: Option<String>,
    revision: i64,
}

fn source_key(source: &Source<'_>) -> Result<PreviewKey, Error> {
    match source {
        Source::Blob { id, .. } => Ok(PreviewKey {
            blob: Some((*id).to_owned()),
            file: None,
            revision: 0,
        }),
        Source::File { path, revision, .. } => Ok(PreviewKey {
            blob: None,
            file: Some(
                path.to_str()
                    .ok_or_else(|| Error::invalid("preview path is not UTF-8"))?
                    .to_owned(),
            ),
            revision: revision.cast_signed(),
        }),
    }
}

fn fits(header: &[u8], max_px: u32) -> bool {
    probe_dimensions(header).is_some_and(|(width, height)| width <= max_px && height <= max_px)
}

async fn render(mime: &str, raw: Vec<u8>, max_px: u32) -> Result<Option<RenderedPreview>, Error> {
    let mime = mime.to_owned();
    tokio::task::spawn_blocking(move || render_if_larger(&mime, &raw, max_px))
        .await
        .map_err(Error::worker("thumbnail"))?
}

fn open_at_revision(path: &Path, revision: u64) -> Result<RegularFile, Error> {
    let file = RegularFile::open(path).map_err(Error::file("open the image"))?;
    verify_revision(file.revision(), revision).map_err(Error::file("open the image"))?;
    Ok(file)
}

pub(super) fn verify_revision(actual: u64, expected: u64) -> Result<(), FileError> {
    if actual == expected {
        return Ok(());
    }
    Err(io::Error::other("file changed before its preview was rendered").into())
}

/// Header bytes read when probing image dimensions before deciding whether to
/// decode.
pub(crate) const HEADER_PROBE_BYTES: usize = 64 * limits::KIB;

const MAX_DECODE_DIM: u32 = 16_384;
const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
const JPEG_QUALITY: u8 = 85;

/// Newly encoded downscaled raster thumbnail ready for persistence or slicing.
#[derive(Debug, Clone)]
pub(crate) struct RenderedPreview {
    /// MIME media type of `bytes` (`image/jpeg` for opaque, `image/png` when
    /// alpha is present).
    pub(crate) mime: String,
    /// Encoded thumbnail payload.
    pub(crate) bytes: Vec<u8>,
}

/// Clamps a requested thumbnail dimension to the server-supported range.
#[must_use]
pub(crate) const fn clamp_px(max_px: u32) -> u32 {
    if max_px < limits::MIN_PREVIEW_PX {
        limits::MIN_PREVIEW_PX
    } else if max_px > limits::MAX_PREVIEW_PX {
        limits::MAX_PREVIEW_PX
    } else {
        max_px
    }
}

/// Returns whether `mime` is a raster image that may benefit from server-side
/// downscaling (SVGs are vectors and always pass through as original bytes).
#[must_use]
pub(crate) fn is_raster_image_mime(mime: &str) -> bool {
    mime.starts_with("image/") && !mime.eq_ignore_ascii_case("image/svg+xml")
}

/// Probes image `(width, height)` from header bytes without decoding pixels.
#[must_use]
pub(crate) fn probe_dimensions(header: &[u8]) -> Option<(u32, u32)> {
    let mut reader = ImageReader::new(Cursor::new(header))
        .with_guessed_format()
        .ok()?;
    reader.limits(decode_limits());
    reader.into_dimensions().ok()
}

/// Returns `Ok(None)` when `raw` is an SVG or already fits within `max_px ×
/// max_px` (probing the header first to skip decoding entirely), or
/// `Ok(Some(..))` with a compact resized thumbnail.
pub(crate) fn render_if_larger(
    original_mime: &str,
    raw: &[u8],
    max_px: u32,
) -> Result<Option<RenderedPreview>, Error> {
    if !is_raster_image_mime(original_mime) {
        return Ok(None);
    }
    let clamped = clamp_px(max_px);
    if let Some((width, height)) = probe_dimensions(raw)
        && width <= clamped
        && height <= clamped
    {
        return Ok(None);
    }
    let mut reader = ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .map_err(|error| Error::Image("identify", error.into()))?;
    reader.limits(decode_limits());
    let image = reader
        .decode()
        .map_err(|error| Error::Image("decode", error))?;
    if image.width() <= clamped && image.height() <= clamped {
        return Ok(None);
    }
    let resized = image.thumbnail(clamped, clamped);
    if resized.color().has_alpha() {
        let rgba = resized.to_rgba8();
        let mut png_bytes = Vec::new();
        let encoder = PngEncoder::new_with_quality(
            &mut png_bytes,
            CompressionType::Fast,
            FilterType::Adaptive,
        );
        image::ImageEncoder::write_image(
            encoder,
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|error| Error::Thumbnail("PNG", error))?;
        Ok(Some(RenderedPreview {
            mime: "image/png".to_owned(),
            bytes: png_bytes,
        }))
    } else {
        let rgb = resized.to_rgb8();
        let mut jpeg_bytes = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, JPEG_QUALITY);
        encoder
            .encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|error| Error::Thumbnail("JPEG", error))?;
        Ok(Some(RenderedPreview {
            mime: "image/jpeg".to_owned(),
            bytes: jpeg_bytes,
        }))
    }
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIM);
    limits.max_image_height = Some(MAX_DECODE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

impl Workspace {
    #[expect(
        clippy::too_many_lines,
        reason = "preview dispatch handles text, image, and binary in one bounded response"
    )]
    pub(crate) async fn read_file_preview(&self, args: ReadFile) -> Result<FileContent, Error> {
        let resolved = self.resolve_file_path(args.root, &args.path).await?;
        let spec = args.window.map_or(
            LineWindowSpec {
                start: 1,
                count: limits::DEFAULT_FILE_WINDOW_LINES,
            },
            |window| LineWindowSpec {
                start: window.start.max(1),
                count: window.count.clamp(1, limits::MAX_FILE_WINDOW_LINES),
            },
        );
        tokio::task::spawn_blocking(move || {
            let mut file = RegularFile::open(&resolved).map_err(Error::file("open the file"))?;
            let size = file.len();
            let path_str = resolved.to_string_lossy().into_owned();
            let guessed = mime_guess::from_path(&resolved)
                .first_raw()
                .unwrap_or("application/octet-stream");
            if guessed.starts_with("image/") {
                let (header, total) = file
                    .read_range(0, 4096)
                    .map_err(Error::file("inspect the image"))?;
                let mime = sniff_mime(&resolved, &header);
                let body = if total > limits::PREVIEW_IMAGE_BYTES as u64 {
                    FileBody::Binary { too_large: true }
                } else {
                    FileBody::Image
                };
                return Ok(FileContent {
                    path: path_str,
                    mime: mime.to_owned(),
                    size: total,
                    body,
                });
            }
            match file.read_line_window(spec, limits::PREVIEW_TEXT_BYTES) {
                Ok(window) => {
                    let mime = if guessed == "application/octet-stream" {
                        "text/plain"
                    } else {
                        guessed
                    };
                    Ok(FileContent {
                        path: path_str,
                        mime: mime.to_owned(),
                        size: window.size,
                        body: FileBody::Text {
                            text: window.text,
                            start_line: window.start_line,
                            line_count: window.line_count,
                            total_lines: window.total_lines,
                            truncated: window.truncated,
                            has_more: window.has_more,
                        },
                    })
                }
                Err(FileError::InvalidUtf8) => Ok(FileContent {
                    path: path_str,
                    mime: guessed.to_owned(),
                    size,
                    body: FileBody::Binary { too_large: false },
                }),
                Err(error) => Err(Error::File("read the file", error)),
            }
        })
        .await
        .map_err(Error::worker("file preview"))?
    }
}

#[cfg(test)]
mod preview_tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{config::Config, workspace::blobs::blob_path};

    #[tokio::test]
    async fn stored_preview_survives_source_removal() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            environment: "test".to_owned(),
            cwd: dir.path().join("cwd"),
            state_dir: dir.path().join("state"),
            socket: dir.path().join("viz.sock"),
            default_harness: None,
            harnesses: BTreeMap::new(),
            environments: BTreeMap::new(),
            quota_groups: BTreeMap::new(),
        };
        fs::create_dir_all(&config.cwd).expect("working directory");
        let (ws, _inbox) = Workspace::open(&config).await.expect("workspace");
        let original = image::RgbImage::from_fn(1600, 1200, |x, y| {
            let noise = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503);
            image::Rgb(noise.to_le_bytes()[..3].try_into().expect("three bytes"))
        });
        let mut png = Vec::new();
        original
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");
        let blob = ws.blobs.put(png).await.expect("source blob");
        let (id, size) = (blob.id.clone(), blob.size);
        ws.db
            .write(async move |tx| {
                blob.adopt(tx, "image/png").await?;
                Ok(())
            })
            .await
            .expect("source row");
        let source = || Source::Blob {
            id: &id,
            size,
            mime: "image/png",
        };
        let first = ws
            .preview(source(), 512, 256 * 1024)
            .await
            .expect("first preview")
            .expect("oversized image renders");
        assert!(first.1 < size, "preview should be smaller than its source");

        fs::rename(
            blob_path(ws.blobs.root(), &id).expect("source path"),
            dir.path().join("moved-source"),
        )
        .expect("move source away");
        let second = ws
            .preview(source(), 512, 256 * 1024)
            .await
            .expect("cached preview")
            .expect("preview stays available");
        assert_eq!(first, second);
    }
}
