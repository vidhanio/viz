//! Root-confined, nonblocking filesystem access shared by `viz-server` and
//! `viz-desktop`.
//!
//! Every operation resolves a validated [`RelPath`] inside a
//! [`cap_std::fs::Dir`] capability root, opens files with `O_NONBLOCK |
//! O_NOCTTY`, and verifies the opened descriptor is a regular file via `fstat`
//! before reading or writing. This prevents path traversal, symlink escapes
//! outside the root, and FIFO or device-node blocking TOCTOU bugs.

use std::{
    ffi::OsStr,
    fmt,
    io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Component, Path, PathBuf},
};

use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions},
};

/// Maximum bytes scanned while skipping lines before or after a requested
/// [`LineWindowSpec`].
const MAX_LINE_SCAN_BYTES: u64 = 16 * 1024 * 1024;

/// Errors returned by confined filesystem operations.
#[derive(Debug, thiserror::Error)]
pub enum FsError {
    /// Path was empty, absolute, contained `.`/`..`, or included NUL bytes.
    #[error("invalid relative path: {0}")]
    InvalidPath(&'static str),
    /// Opened descriptor was not a regular file (e.g., directory, FIFO, or
    /// device).
    #[error("path is not a regular file")]
    NotRegularFile,
    /// A symlink was encountered when symlink following was disallowed.
    #[error("symlinks are not allowed for this operation")]
    Symlink,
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

/// A validated non-empty relative path whose components are all
/// [`Component::Normal`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RelPath(PathBuf);

impl RelPath {
    /// Validates a UTF-8 relative path string.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if `raw` is empty, absolute, contains
    /// NUL bytes, or includes any `.`, `..`, or root/prefix component.
    pub fn parse(raw: &str) -> Result<Self, FsError> {
        if raw.is_empty() {
            return Err(FsError::InvalidPath("path is empty"));
        }
        if raw.as_bytes().contains(&0) {
            return Err(FsError::InvalidPath("path contains NUL byte"));
        }
        Self::from_path(Path::new(raw))
    }

    /// Validates an OS [`Path`] as a non-empty normal-component relative path.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidPath`] if `path` is empty or contains any
    /// non-normal component.
    pub fn from_path(path: &Path) -> Result<Self, FsError> {
        if path.as_os_str().is_empty() {
            return Err(FsError::InvalidPath("path is empty"));
        }
        let mut normalized = PathBuf::new();
        let mut count = 0usize;
        for component in path.components() {
            match component {
                Component::Normal(part) => {
                    if part.as_encoded_bytes().contains(&0) {
                        return Err(FsError::InvalidPath("path contains NUL byte"));
                    }
                    normalized.push(part);
                    count += 1;
                }
                Component::CurDir => {
                    return Err(FsError::InvalidPath("'.' components are not allowed"));
                }
                Component::ParentDir => {
                    return Err(FsError::InvalidPath("'..' components are not allowed"));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(FsError::InvalidPath("absolute paths are not allowed"));
                }
            }
        }
        if count == 0 {
            return Err(FsError::InvalidPath("path is empty"));
        }
        Ok(Self(normalized))
    }

    /// Borrow the validated relative path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    fn split_parent_leaf(&self) -> (Option<&Path>, &OsStr) {
        let leaf = self
            .0
            .file_name()
            .expect("RelPath always contains at least one normal component");
        let parent = self.0.parent().filter(|p| !p.as_os_str().is_empty());
        (parent, leaf)
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

/// Capability-confined root directory backed by [`cap_std::fs::Dir`].
pub struct Root {
    dir: Dir,
}

impl fmt::Debug for Root {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Root").finish_non_exhaustive()
    }
}

impl Root {
    /// Opens an existing directory as a confined filesystem root.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] if `path` cannot be opened as a directory.
    pub fn open(path: &Path) -> Result<Self, FsError> {
        Ok(Self {
            dir: Dir::open_ambient_dir(path, ambient_authority())?,
        })
    }

    /// Opens an existing regular file confined within this root using
    /// `O_NONBLOCK | O_NOCTTY` and verifies `fstat` reports a regular file.
    ///
    /// Symlinks that resolve within the root are permitted by `cap-std`;
    /// symlinks escaping the root are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::NotRegularFile`] for FIFOs, directories, sockets, or
    /// device nodes, or [`FsError::Io`] on open/confinement failure.
    pub fn open_regular(&self, rel: &RelPath) -> Result<RegularFile, FsError> {
        let mut options = OpenOptions::new();
        options.read(true);
        apply_nonblock(&mut options, false);
        let file = self.dir.open_with(rel.as_path(), &options)?;
        RegularFile::from_opened(file)
    }

    /// Opens a regular file inside this root without following symlinks at any
    /// path component.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Symlink`] if any component is a symlink,
    /// [`FsError::NotRegularFile`] if the opened target is not a regular file,
    /// or [`FsError::Io`] on I/O error.
    pub fn open_regular_nofollow(&self, rel: &RelPath) -> Result<RegularFile, FsError> {
        let (parent, leaf) = rel.split_parent_leaf();
        let parent_dir = match parent {
            Some(parent_rel) => self.open_dir_nofollow(parent_rel, false)?,
            None => self.dir.try_clone()?,
        };
        RegularFile::from_opened(open_leaf_nofollow(&parent_dir, leaf)?)
    }

    /// Atomically writes `bytes` to `rel` inside this root with owner-only
    /// (`0600`) permissions on Unix.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Symlink`] if a parent component is a symlink, or
    /// [`FsError::Io`] if creating parent directories, writing, syncing, or
    /// renaming fails.
    pub fn write_atomic_private(&self, rel: &RelPath, bytes: &[u8]) -> Result<(), FsError> {
        let (parent, leaf) = rel.split_parent_leaf();
        let parent_dir = match parent {
            Some(parent_rel) => self.open_dir_nofollow(parent_rel, true)?,
            None => self.dir.try_clone()?,
        };
        let (mut file, temp) = PrivateTemp::create(&parent_dir)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        parent_dir.rename(&temp.name, &parent_dir, leaf)?;
        temp.disarm();
        Ok(())
    }

    /// Returns whether `rel` exists within this root without following a
    /// trailing symlink.
    #[must_use]
    pub fn exists(&self, rel: &RelPath) -> bool {
        self.dir.symlink_metadata(rel.as_path()).is_ok()
    }

    /// Removes the file at `rel` confined within this root.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] if unlinking fails.
    pub fn remove_file(&self, rel: &RelPath) -> Result<(), FsError> {
        self.dir.remove_file(rel.as_path())?;
        Ok(())
    }

    #[cfg(unix)]
    fn open_dir_nofollow(&self, rel: &Path, create: bool) -> Result<Dir, FsError> {
        use std::os::fd::AsFd as _;

        use rustix::fs::{Mode, OFlags, openat};

        let mut current = self.dir.try_clone()?;
        for component in rel.components() {
            let Component::Normal(part) = component else {
                return Err(FsError::InvalidPath("expected normal directory component"));
            };
            if create {
                create_dir_if_missing(&current, part)?;
            }
            let fd = openat(
                current.as_fd(),
                part,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|errno| {
                if errno == rustix::io::Errno::LOOP
                    || (errno == rustix::io::Errno::NOTDIR
                        && current
                            .symlink_metadata(part)
                            .is_ok_and(|meta| meta.is_symlink()))
                {
                    FsError::Symlink
                } else {
                    FsError::Io(io::Error::from(errno))
                }
            })?;
            current = Dir::from_std_file(std::fs::File::from(fd));
        }
        Ok(current)
    }

    #[cfg(not(unix))]
    fn open_dir_nofollow(&self, rel: &Path, create: bool) -> Result<Dir, FsError> {
        let mut current = self.dir.try_clone()?;
        for component in rel.components() {
            let Component::Normal(part) = component else {
                return Err(FsError::InvalidPath("expected normal directory component"));
            };
            if create {
                create_dir_if_missing(&current, part)?;
            }
            let meta = current.symlink_metadata(part)?;
            if meta.file_type().is_symlink() {
                return Err(FsError::Symlink);
            }
            current = current.open_dir(part)?;
        }
        Ok(current)
    }
}

/// An opened regular file verified by `fstat`.
pub struct RegularFile {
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
pub struct LineWindowSpec {
    /// 1-based starting line number (`>= 1`).
    pub start: u32,
    /// Maximum number of lines to return (`>= 1`).
    pub count: u32,
}

/// Result of reading a bounded line window from a UTF-8 text file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextWindow {
    /// UTF-8 text for the returned lines.
    pub text: String,
    /// 1-based line number of the first line in `text`.
    pub start_line: u32,
    /// Number of lines contained in `text`.
    pub line_count: u32,
    /// Total lines in the file when the window reaches EOF.
    pub total_lines: Option<u32>,
    /// Whether the returned content excludes part of the file.
    pub truncated: bool,
    /// Whether more lines exist after the returned window.
    pub has_more: bool,
    /// File length reported by `fstat` at open time.
    pub size: u64,
}

impl RegularFile {
    fn from_opened(file: File) -> Result<Self, FsError> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(FsError::NotRegularFile);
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
    pub const fn len(&self) -> u64 {
        self.size
    }

    /// Deterministic fingerprint of this descriptor's `fstat` identity and
    /// timestamps, used to detect mid-transfer replacement or same-size edits.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the file is empty according to `fstat`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// Reads at most `len` bytes starting at `offset`, returning `(bytes,
    /// total_size)`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] on seek or read failure.
    pub fn read_range(&mut self, offset: u64, len: usize) -> Result<(Vec<u8>, u64), FsError> {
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

    fn verify_revision(&self) -> Result<(), FsError> {
        if file_revision(&self.file.metadata()?) != self.revision {
            return Err(std::io::Error::other("file changed during read").into());
        }
        Ok(())
    }

    /// Reads the entire file, failing with [`FsError::TooLarge`] if it exceeds
    /// `limit` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::TooLarge`] if the file size or read stream exceeds
    /// `limit`, or [`FsError::Io`] on read failure.
    pub fn read_exact_bounded(mut self, limit: u64) -> Result<Vec<u8>, FsError> {
        if self.size > limit {
            return Err(FsError::TooLarge { limit });
        }
        let mut bytes = Vec::new();
        self.file.seek(SeekFrom::Start(0))?;
        (&mut self.file)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(FsError::TooLarge { limit });
        }
        self.verify_revision()?;
        Ok(bytes)
    }

    /// Reads a 1-based line window, bounding both skipped and returned bytes
    /// and stopping the scan at the end of the requested window or at EOF.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::InvalidUtf8`] if the file contains binary data or
    /// the returned text is invalid UTF-8, [`FsError::TooLarge`] if reaching
    /// `window.start` exceeds the scan limit, or [`FsError::Io`] on read
    /// failure.
    pub fn read_line_window(
        self,
        window: LineWindowSpec,
        max_bytes: usize,
    ) -> Result<TextWindow, FsError> {
        let size = self.size;
        let start_line = window.start.max(1);
        let mut reader = BufReader::with_capacity(16 * 1024, self.file);
        let initial = reader.fill_buf()?;
        let initial_truncated = u64::try_from(initial.len()).is_ok_and(|len| size > len);
        if looks_binary(initial, initial_truncated) {
            return Err(FsError::InvalidUtf8);
        }

        let mut scan_budget = MAX_LINE_SCAN_BYTES;
        let (current_line, reached_start) =
            scan_lines(&mut reader, start_line - 1, &mut scan_budget, &[])?;
        if !reached_start {
            return Err(FsError::TooLarge {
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
                return Err(FsError::InvalidUtf8);
            }
            line_count += 1;
        }
        let has_more = deferred_line || !reader.fill_buf()?.is_empty();
        let total_lines = (!has_more).then_some(current_line.saturating_add(line_count));
        let text = decode_utf8_prefix(&out, byte_capped).ok_or(FsError::InvalidUtf8)?;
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

/// Sniffs a MIME type from magic bytes first, falling back to `path`'s
/// extension.
#[must_use]
pub fn sniff_mime(path: &Path, prefix: &[u8]) -> &'static str {
    if let Some(kind) = infer::get(prefix) {
        return kind.mime_type();
    }
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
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
fn utf8_tail(bytes: &[u8]) -> Result<&[u8], FsError> {
    if bytes.contains(&0) {
        return Err(FsError::InvalidUtf8);
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => Ok(&[]),
        Err(error) if error.error_len().is_none() => Ok(&bytes[error.valid_up_to()..]),
        Err(_) => Err(FsError::InvalidUtf8),
    }
}

/// Validates skipped bytes without allocating a line buffer. A UTF-8 character
/// can straddle two reader buffers or the cut between a preview and its tail.
fn scan_lines(
    reader: &mut BufReader<File>,
    target: u32,
    budget: &mut u64,
    prefix: &[u8],
) -> Result<(u32, bool), FsError> {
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
                Err(FsError::InvalidUtf8)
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
fn open_leaf_nofollow(dir: &Dir, leaf: &OsStr) -> Result<File, FsError> {
    use std::os::fd::AsFd as _;

    use rustix::fs::{Mode, OFlags, openat};

    let fd = openat(
        dir.as_fd(),
        leaf,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| map_nofollow_err(io::Error::from(errno)))?;
    Ok(File::from_std(std::fs::File::from(fd)))
}

#[cfg(not(unix))]
fn open_leaf_nofollow(dir: &Dir, leaf: &OsStr) -> Result<File, FsError> {
    if dir.symlink_metadata(leaf)?.is_symlink() {
        return Err(FsError::Symlink);
    }
    Ok(dir.open(leaf)?)
}

#[cfg(unix)]
fn apply_nonblock(options: &mut OpenOptions, nofollow: bool) {
    use cap_std::fs::OpenOptionsExt as _;
    use rustix::fs::OFlags;

    let mut flags = OFlags::NONBLOCK | OFlags::NOCTTY;
    if nofollow {
        flags |= OFlags::NOFOLLOW;
    }
    options.custom_flags(flags.bits().cast_signed());
}

#[cfg(not(unix))]
fn apply_nonblock(_options: &mut OpenOptions, _nofollow: bool) {}

fn create_dir_if_missing(dir: &Dir, name: &OsStr) -> io::Result<()> {
    match dir.create_dir(name) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Both cleanup and publication use the opened directory. Looking up an
/// ambient path again would let a concurrent directory replacement redirect
/// the write.
struct PrivateTemp<'a> {
    dir: &'a Dir,
    name: String,
    armed: bool,
}

impl<'a> PrivateTemp<'a> {
    fn create(dir: &'a Dir) -> io::Result<(File, Self)> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        apply_nonblock(&mut options, true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        for _ in 0..16 {
            let name = format!(".viz-tmp-{}", uuid::Uuid::new_v4());
            match dir.open_with(&name, &options) {
                Ok(file) => {
                    return Ok((
                        file,
                        Self {
                            dir,
                            name,
                            armed: true,
                        },
                    ));
                }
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

impl Drop for PrivateTemp<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

#[cfg(unix)]
fn map_nofollow_err(error: io::Error) -> FsError {
    if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
        FsError::Symlink
    } else {
        FsError::Io(error)
    }
}

fn file_revision(meta: &cap_std::fs::Metadata) -> u64 {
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
        use cap_std::fs::MetadataExt as _;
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
            && let Ok(elapsed) = modified
                .into_std()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
        {
            hash = mix(hash, elapsed.as_secs());
            hash = mix(hash, u64::from(elapsed.subsec_nanos()));
        }
    }
    hash
}
