//! Nonblocking regular-file I/O, bounded line-window reads, MIME sniffing, and
//! private atomic writes for `viz-server`.
//!
//! Files opened for preview or streaming use `O_NONBLOCK | O_NOCTTY` on Unix
//! and verify `fstat` reports a regular file before reading, preventing FIFOs,
//! sockets, or device nodes from blocking worker threads.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Component, Path, PathBuf},
};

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

        let mut out = Vec::new();
        let mut line_count = 0;
        let mut byte_capped = false;
        let mut deferred_line = false;
        while line_count < window.count.max(1) {
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining == 0 {
                deferred_line = !reader.fill_buf()?.is_empty();
                break;
            }
            let before = out.len();
            let read = read_line_bounded(&mut reader, &mut out, remaining.saturating_add(1))?;
            if read == 0 {
                break;
            }
            let utf8_tail = utf8_tail(&out[before..])?;
            if read > remaining {
                byte_capped = true;
                if line_count == 0 {
                    let complete = out.ends_with(b"\n");
                    if !complete {
                        let (_, complete) =
                            scan_lines(&mut reader, 1, &mut scan_budget, utf8_tail)?;
                        deferred_line = !complete;
                    }
                    out.truncate(max_bytes);
                    line_count = 1;
                } else {
                    out.truncate(before);
                    deferred_line = true;
                }
                break;
            }
            if !utf8_tail.is_empty() {
                return Err(FileError::InvalidUtf8);
            }
            line_count += 1;
        }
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

/// Atomically writes `bytes` to `path` with owner-only (`0600`) permissions on
/// Unix, creating missing parent directories with `0700`.
pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
        })?;
    ensure_private_dir(parent)?;
    let (mut file, temp) = PrivateTemp::create(parent)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp.path, path)?;
    temp.disarm();
    sync_dir(parent)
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

struct PrivateTemp {
    path: PathBuf,
    armed: bool,
}

impl PrivateTemp {
    fn create(dir: &Path) -> io::Result<(File, Self)> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        for _ in 0..16 {
            let path = dir.join(format!(".viz-tmp-{}", uuid::Uuid::new_v4()));
            match options.open(&path) {
                Ok(file) => return Ok((file, Self { path, armed: true })),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "temporary file name collision",
        ))
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PrivateTemp {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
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
        if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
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
        write_atomic_private(&file_path, b"one\ntwo\nthree\nfour\n").unwrap();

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
        write_atomic_private(&bin_path, &[0x00, 0xff, 0x01, 0x02]).unwrap();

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
