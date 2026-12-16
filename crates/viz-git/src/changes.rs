//! Checkout status and unified diff output.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use crate::{Error, Repository, bytes_path, command, failure, run, run_bounded, trim_newline};

const MAX_DIFF_BYTES: usize = 512 * 1024;
const MAX_UNTRACKED_PREVIEW_BYTES: usize = 64 * 1024;

/// A tracked file's change state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Conflicted,
}

/// One staged or unstaged path change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// Destination path, or the original path for a deletion.
    pub path: PathBuf,
    /// Source path when the change is a rename or copy.
    pub previous_path: Option<PathBuf>,
    /// What happened to the path.
    pub state: FileState,
}

/// Staged, unstaged, and untracked checkout changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// Changes in the index.
    pub staged: Vec<ChangedFile>,
    /// Changes in the working tree.
    pub unstaged: Vec<ChangedFile>,
    /// Untracked paths relative to the checkout root.
    pub untracked: Vec<PathBuf>,
}

/// Unified diff text with truncation information.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diff {
    /// Unified diff of tracked changes, followed by previews of untracked text
    /// files.
    pub text: String,
    /// Whether Git output or a file preview was cut by a size cap.
    pub truncated: bool,
}

impl Repository {
    /// Staged, unstaged, and untracked changes in the checkout.
    ///
    /// # Errors
    /// Returns an error for a bare repository or when Git cannot report
    /// status.
    pub async fn status(&self) -> Result<Status, Error> {
        let mut git = command(self.checkout_path()?);
        git.args([
            "-c",
            "status.renames=true",
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
        ]);
        let output = run(git).await?;
        Status::parse(&output)
    }

    /// Unified diff of tracked changes against `HEAD`, plus previews of
    /// untracked text files.
    ///
    /// `path_filter` is a path relative to the checkout root; `None` includes
    /// every change. Tracked output is capped at 512 KiB and untracked previews
    /// at 64 KiB.
    ///
    /// # Errors
    /// Returns an error for a bare repository or when Git cannot produce the
    /// diff.
    pub async fn diff(&self, path_filter: Option<&Path>) -> Result<Diff, Error> {
        let root = self.checkout_path()?;
        let base = match self.head().await? {
            Some(head) => head,
            None => self.empty_tree().await?,
        };
        let mut git = diff_command(root);
        git.arg("diff").arg(&base);
        git.args([
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-relative",
            "--submodule=short",
        ]);
        if let Some(path) = path_filter {
            git.arg("--").arg(path);
        }
        let output = run_bounded(&mut git, MAX_DIFF_BYTES).await?;
        if !output.status.success() {
            return Err(failure(&git, &output.stderr));
        }
        let mut diff = Diff {
            text: truncate_diff(&output.stdout, output.truncated),
            truncated: output.truncated,
        };
        let mut untracked = self.untracked_paths().await?;
        untracked.sort();
        append_untracked_previews(&mut diff, root, &untracked, path_filter).await?;
        Ok(diff)
    }

    async fn empty_tree(&self) -> Result<String, Error> {
        let mut git = command(self.open_path());
        git.args(["hash-object", "-t", "tree", "/dev/null"]);
        let output = run(git).await?;
        let hash = String::from_utf8_lossy(trim_newline(&output)).into_owned();
        if hash.is_empty() {
            return Err(Error::Invalid("empty tree hash"));
        }
        Ok(hash)
    }

    async fn untracked_paths(&self) -> Result<Vec<PathBuf>, Error> {
        let mut git = command(self.checkout_path()?);
        git.args(["ls-files", "--others", "--exclude-standard", "-z"]);
        let output = run(git).await?;
        Ok(output
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(bytes_path)
            .collect())
    }
}

impl FileState {
    const fn from_code(code: u8) -> Result<Option<Self>, Error> {
        Ok(match code {
            b'.' => None,
            b'A' => Some(Self::Added),
            b'M' => Some(Self::Modified),
            b'D' => Some(Self::Deleted),
            b'R' => Some(Self::Renamed),
            b'C' => Some(Self::Copied),
            b'T' => Some(Self::TypeChanged),
            b'U' => Some(Self::Conflicted),
            _ => return Err(Error::Invalid("git status output")),
        })
    }
}

impl Status {
    /// Whether the checkout has no staged, unstaged, or untracked changes.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty() && self.untracked.is_empty()
    }

    fn parse(output: &[u8]) -> Result<Self, Error> {
        let mut status = Self::default();
        let mut records = output.split(|byte| *byte == 0);
        while let Some(record) = records.next() {
            if let Some(path) = record.strip_prefix(b"? ") {
                status.untracked.push(bytes_path(path));
            } else if let Some(rest) = record.strip_prefix(b"1 ") {
                let fields = split_fields(rest, 8)?;
                status.push_entry(fields[0], fields[7], None)?;
            } else if let Some(rest) = record.strip_prefix(b"2 ") {
                let fields = split_fields(rest, 9)?;
                let original = records
                    .next()
                    .filter(|path| !path.is_empty())
                    .ok_or(Error::Invalid("git status output"))?;
                status.push_entry(fields[0], fields[8], Some(original))?;
            } else if let Some(rest) = record.strip_prefix(b"u ") {
                let fields = split_fields(rest, 10)?;
                status.unstaged.push(ChangedFile {
                    path: bytes_path(fields[9]),
                    previous_path: None,
                    state: FileState::Conflicted,
                });
            }
        }
        status
            .staged
            .sort_by(|left, right| left.path.cmp(&right.path));
        status
            .unstaged
            .sort_by(|left, right| left.path.cmp(&right.path));
        status.untracked.sort();
        Ok(status)
    }

    fn push_entry(&mut self, xy: &[u8], path: &[u8], original: Option<&[u8]>) -> Result<(), Error> {
        let [staged_code, unstaged_code] = xy else {
            return Err(Error::Invalid("git status output"));
        };
        let path = bytes_path(path);
        if let Some(state) = FileState::from_code(*staged_code)? {
            let previous_path = match state {
                FileState::Renamed | FileState::Copied => Some(bytes_path(
                    original.ok_or(Error::Invalid("git status output"))?,
                )),
                FileState::Added
                | FileState::Modified
                | FileState::Deleted
                | FileState::TypeChanged
                | FileState::Conflicted => None,
            };
            self.staged.push(ChangedFile {
                path: path.clone(),
                previous_path,
                state,
            });
        }
        if let Some(state) = FileState::from_code(*unstaged_code)? {
            self.unstaged.push(ChangedFile {
                path,
                previous_path: None,
                state,
            });
        }
        Ok(())
    }
}

fn split_fields(rest: &[u8], count: usize) -> Result<Vec<&[u8]>, Error> {
    let fields = rest.splitn(count, |byte| *byte == b' ').collect::<Vec<_>>();
    if fields.len() != count {
        return Err(Error::Invalid("git status output"));
    }
    Ok(fields)
}

fn diff_command(root: &Path) -> tokio::process::Command {
    let mut git = command(root);
    git.args([
        "-c",
        "diff.noprefix=false",
        "-c",
        "diff.mnemonicPrefix=false",
        "-c",
        "diff.relative=false",
        "-c",
        "core.quotePath=false",
        "-c",
        "diff.suppressBlankEmpty=false",
        "--literal-pathspecs",
    ]);
    git
}

fn truncate_diff(bytes: &[u8], truncated: bool) -> String {
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    if truncated && let Some(end) = text.rfind('\n') {
        text.truncate(end + 1);
    }
    text
}

async fn append_untracked_previews(
    diff: &mut Diff,
    root: &Path,
    untracked: &[PathBuf],
    path_filter: Option<&Path>,
) -> Result<(), Error> {
    let mut remaining = MAX_UNTRACKED_PREVIEW_BYTES;
    for path in untracked {
        if !matches_filter(path, path_filter) {
            continue;
        }
        if remaining == 0 {
            diff.truncated = true;
            break;
        }
        let absolute = root.join(path);
        let metadata = tokio::fs::symlink_metadata(&absolute).await?;
        let (preview, mode) = if metadata.file_type().is_symlink() {
            let target = tokio::fs::read_link(&absolute).await?;
            (
                Preview {
                    bytes: target.as_os_str().as_encoded_bytes().to_vec(),
                    truncated: false,
                },
                "120000",
            )
        } else if metadata.is_file() {
            let Some(preview) = read_preview(&absolute, remaining).await? else {
                continue;
            };
            (preview, "100644")
        } else {
            continue;
        };
        if preview.bytes.contains(&0) {
            continue;
        }
        let mut entry = render_untracked(path, &preview.bytes, mode);
        let truncated = if entry.len() > remaining {
            truncate_text(&mut entry, remaining);
            true
        } else {
            preview.truncated
        };
        if entry.is_empty() {
            diff.truncated = true;
            break;
        }
        if !diff.text.is_empty() && !diff.text.ends_with('\n') {
            diff.text.push('\n');
        }
        diff.text.push_str(&entry);
        remaining -= entry.len();
        if truncated {
            diff.truncated = true;
        }
    }
    Ok(())
}

fn truncate_text(text: &mut String, limit: usize) {
    let mut end = limit.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    if end == limit
        && let Some(newline) = text.rfind('\n')
    {
        text.truncate(newline + 1);
    }
}

fn matches_filter(path: &Path, filter: Option<&Path>) -> bool {
    filter.is_none_or(|filter| path == filter || path.starts_with(filter))
}

struct Preview {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn read_preview(path: &Path, limit: usize) -> Result<Option<Preview>, Error> {
    use tokio::io::AsyncReadExt as _;

    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    let mut file = match options.open(path).await {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    let truncated = {
        let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
        let mut limited = (&mut file).take(cap);
        limited.read_to_end(&mut bytes).await?;
        bytes.len() > limit
    };
    bytes.truncate(limit);
    if truncated && let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') {
        bytes.truncate(end + 1);
    }
    Ok(Some(Preview { bytes, truncated }))
}

fn render_untracked(path: &Path, bytes: &[u8], mode: &str) -> String {
    let path = path.to_string_lossy();
    let content = String::from_utf8_lossy(bytes);
    let lines = content.split_inclusive('\n').collect::<Vec<_>>();
    let mut text = String::new();
    writeln!(text, "diff --git a/{path} b/{path}").expect("writing to a String cannot fail");
    writeln!(text, "new file mode {mode}").expect("writing to a String cannot fail");
    writeln!(text, "--- /dev/null").expect("writing to a String cannot fail");
    writeln!(text, "+++ b/{path}").expect("writing to a String cannot fail");
    if !lines.is_empty() {
        writeln!(text, "@@ -0,0 +1,{} @@", lines.len()).expect("writing to a String cannot fail");
        for line in lines {
            text.push('+');
            text.push_str(line);
            if !line.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    text
}
