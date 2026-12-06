//! Bounded change summaries and patches, with staged and unstaged sides
//! reported separately.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use tokio::{io::AsyncReadExt as _, process::Command};
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, bytes_path, command, run, run_limited, trim_newline};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SUMMARY_BYTES: u64 = 16 * MAX_FILE_BYTES;
const MAX_FILES: usize = 1_000;
const MAX_PATH_BYTES: usize = 128 * 1024;
/// Bytes reserved for a file's JSON keys, modes, stats, and separators.
const FILE_COST: usize = 192;
/// Bytes reserved for a hunk's JSON keys and ranges.
const HUNK_COST: usize = 112;
/// Bytes reserved per diff line for its kind, quotes, and separators.
const LINE_COST: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
    TypeChanged,
    Conflicted,
    Untracked,
    Other,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LineStats {
    pub added: usize,
    pub removed: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub staged: Vec<ChangedFile>,
    pub unstaged: Vec<ChangedFile>,
    pub stats: LineStats,
    pub incomplete: bool,
}

/// Staged and unstaged diffs share one response budget.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diff {
    pub staged: Vec<FileDiff>,
    pub unstaged: Vec<FileDiff>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub file: ChangedFile,
    pub old_mode: Option<u16>,
    pub new_mode: Option<u16>,
    pub content: DiffContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffContent {
    Text(Vec<Hunk>),
    Binary,
    Submodule,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub header: HunkHeader,
    pub lines: Vec<(DiffLineKind, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HunkHeader {
    pub before_hunk_start: u32,
    pub before_hunk_len: u32,
    pub after_hunk_start: u32,
    pub after_hunk_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub old_path: Option<PathBuf>,
    pub new_path: Option<PathBuf>,
    pub kind: FileKind,
    pub incomplete: bool,
    pub stats: Option<LineStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Add,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Index,
    Worktree,
}

#[derive(Debug, Default)]
struct Status {
    staged: Vec<Delta>,
    unstaged: Vec<Delta>,
}

impl Status {
    const fn is_empty(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty()
    }

    fn push(&mut self, staged: Option<Delta>, unstaged: Option<Delta>) {
        self.staged.extend(staged);
        self.unstaged.extend(unstaged);
    }
}

type Split = (Option<Delta>, Option<Delta>);

#[derive(Debug, Clone)]
struct Delta {
    old_path: Option<PathBuf>,
    new_path: Option<PathBuf>,
    kind: FileKind,
    old_mode: Option<u16>,
    new_mode: Option<u16>,
}

impl Delta {
    fn key(&self) -> &Path {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .expect("a change has a path")
    }

    fn is_submodule(&self) -> bool {
        self.old_mode == Some(0o160_000) || self.new_mode == Some(0o160_000)
    }

    fn is_special(&self) -> bool {
        matches!(self.kind, FileKind::Conflicted | FileKind::Untracked) || self.is_submodule()
    }

    fn into_changed(self, stats: Option<LineStats>, incomplete: bool) -> ChangedFile {
        ChangedFile {
            old_path: self.old_path,
            new_path: self.new_path,
            kind: self.kind,
            incomplete,
            stats,
        }
    }
}

pub async fn changes(repo: &Repository, cancel: &CancellationToken) -> Result<Changes, Error> {
    let status = status(repo, cancel).await?;
    if status.is_empty() {
        return Ok(Changes::default());
    }
    let staged_stats = numstat(repo, Stage::Index, cancel).await?;
    let unstaged_stats = numstat(repo, Stage::Worktree, cancel).await?;
    let mut budget = SummaryBudget::new();
    let staged = summarize(repo, &status.staged, &staged_stats, &mut budget).await?;
    let unstaged = summarize(repo, &status.unstaged, &unstaged_stats, &mut budget).await?;
    Ok(Changes {
        staged,
        unstaged,
        stats: budget.stats,
        incomplete: budget.incomplete,
    })
}

pub async fn diff(
    repo: &Repository,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Diff, Error> {
    let status = status(repo, cancel).await?;
    if status.is_empty() {
        return Ok(Diff::default());
    }
    let staged_stats = numstat(repo, Stage::Index, cancel).await?;
    let unstaged_stats = numstat(repo, Stage::Worktree, cancel).await?;
    let (staged_patch, staged_truncated) = patch(repo, Stage::Index, max_bytes, cancel).await?;
    let (unstaged_patch, unstaged_truncated) =
        patch(repo, Stage::Worktree, max_bytes, cancel).await?;
    let mut budget = DiffBudget::new(max_bytes);
    budget.truncated = staged_truncated || unstaged_truncated;
    let staged = build_diffs(
        repo,
        Side {
            deltas: &status.staged,
            stats: &staged_stats,
            patches: &staged_patch,
            truncated: staged_truncated,
        },
        &mut budget,
        cancel,
    )
    .await?;
    let unstaged = build_diffs(
        repo,
        Side {
            deltas: &status.unstaged,
            stats: &unstaged_stats,
            patches: &unstaged_patch,
            truncated: unstaged_truncated,
        },
        &mut budget,
        cancel,
    )
    .await?;
    Ok(Diff {
        staged,
        unstaged,
        truncated: budget.truncated,
    })
}

async fn status(repo: &Repository, cancel: &CancellationToken) -> Result<Status, Error> {
    let mut git = command(repo.open_path());
    git.args([
        "-c",
        "status.renames=true",
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
    ]);
    parse_status(&run(git, cancel).await?)
}

fn parse_status(output: &[u8]) -> Result<Status, Error> {
    let fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
    let mut status = Status::default();
    let mut index = 0;
    while index < fields.len() {
        index += parse_entry(&fields, index, &mut status)?;
    }
    Ok(status)
}

fn parse_entry(fields: &[&[u8]], index: usize, status: &mut Status) -> Result<usize, Error> {
    let entry = fields[index];
    let Some(&tag) = entry.first() else {
        return Ok(1);
    };
    match tag {
        b'#' | b'!' => Ok(1),
        b'1' => {
            let (staged, unstaged) = ordinary(entry)?;
            status.push(staged, unstaged);
            Ok(1)
        }
        b'2' => {
            let original = fields
                .get(index + 1)
                .ok_or(Error::Invalid("git status rename"))?;
            let (staged, unstaged) = renamed(entry, original)?;
            status.push(staged, unstaged);
            Ok(2)
        }
        b'u' => {
            status.unstaged.push(conflicted(entry)?);
            Ok(1)
        }
        b'?' => {
            status.unstaged.push(untracked(entry)?);
            Ok(1)
        }
        _ => Err(Error::Invalid("git status entry")),
    }
}

fn ordinary(entry: &[u8]) -> Result<Split, Error> {
    let fields = split(entry, 9)?;
    let (x, y) = pair(fields[1])?;
    let path = bytes_path(fields[8]);
    let old_mode = mode(fields[3])?;
    let index_mode = mode(fields[4])?;
    let worktree_mode = mode(fields[5])?;
    Ok((
        delta(x, &path, old_mode, index_mode),
        delta(y, &path, index_mode, worktree_mode),
    ))
}

fn renamed(entry: &[u8], original: &[u8]) -> Result<Split, Error> {
    let fields = split(entry, 10)?;
    let (x, y) = pair(fields[1])?;
    let path = bytes_path(fields[9]);
    let original = bytes_path(original);
    let old_mode = mode(fields[3])?;
    let index_mode = mode(fields[4])?;
    let worktree_mode = mode(fields[5])?;
    Ok((
        rename_delta(x, &original, &path, old_mode, index_mode),
        rename_delta(y, &original, &path, index_mode, worktree_mode),
    ))
}

fn conflicted(entry: &[u8]) -> Result<Delta, Error> {
    let fields = split(entry, 11)?;
    Ok(Delta {
        old_path: None,
        new_path: Some(bytes_path(fields[10])),
        kind: FileKind::Conflicted,
        old_mode: None,
        new_mode: mode(fields[6])?,
    })
}

fn untracked(entry: &[u8]) -> Result<Delta, Error> {
    let path = entry
        .get(2..)
        .ok_or(Error::Invalid("git status untracked"))?;
    Ok(Delta {
        old_path: None,
        new_path: Some(bytes_path(path)),
        kind: FileKind::Untracked,
        old_mode: None,
        new_mode: None,
    })
}

fn delta(code: u8, path: &Path, old_mode: Option<u16>, new_mode: Option<u16>) -> Option<Delta> {
    if code == b'.' {
        return None;
    }
    let (old_path, new_path) = match code {
        b'A' => (None, Some(path.to_path_buf())),
        b'D' => (Some(path.to_path_buf()), None),
        _ => (Some(path.to_path_buf()), Some(path.to_path_buf())),
    };
    Some(Delta {
        old_path,
        new_path,
        kind: kind(code),
        old_mode,
        new_mode,
    })
}

fn rename_delta(
    code: u8,
    original: &Path,
    path: &Path,
    old_mode: Option<u16>,
    new_mode: Option<u16>,
) -> Option<Delta> {
    if code == b'.' {
        return None;
    }
    let kind = match code {
        b'R' => FileKind::Renamed,
        b'C' => FileKind::Copied,
        other => kind(other),
    };
    Some(Delta {
        old_path: Some(original.to_path_buf()),
        new_path: Some(path.to_path_buf()),
        kind,
        old_mode,
        new_mode,
    })
}

const fn kind(code: u8) -> FileKind {
    match code {
        b'A' => FileKind::Added,
        b'D' => FileKind::Deleted,
        b'M' => FileKind::Modified,
        b'R' => FileKind::Renamed,
        b'C' => FileKind::Copied,
        b'T' => FileKind::TypeChanged,
        _ => FileKind::Other,
    }
}

fn split(entry: &[u8], count: usize) -> Result<Vec<&[u8]>, Error> {
    let fields = entry
        .splitn(count, |byte| *byte == b' ')
        .collect::<Vec<_>>();
    if fields.len() != count {
        return Err(Error::Invalid("git status fields"));
    }
    Ok(fields)
}

const fn pair(xy: &[u8]) -> Result<(u8, u8), Error> {
    if xy.len() != 2 {
        return Err(Error::Invalid("git status pair"));
    }
    Ok((xy[0], xy[1]))
}

fn mode(bytes: &[u8]) -> Result<Option<u16>, Error> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(Error::Invalid("git status mode"));
    };
    let Ok(value) = u16::from_str_radix(text, 8) else {
        return Err(Error::Invalid("git status mode"));
    };
    Ok((value != 0).then_some(value))
}

async fn numstat(
    repo: &Repository,
    stage: Stage,
    cancel: &CancellationToken,
) -> Result<HashMap<PathBuf, Option<LineStats>>, Error> {
    let mut git = diff_command(repo, stage);
    git.args(["--numstat", "-z"]);
    parse_numstat(&run(git, cancel).await?)
}

fn parse_numstat(output: &[u8]) -> Result<HashMap<PathBuf, Option<LineStats>>, Error> {
    let fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
    let mut stats = HashMap::new();
    let mut index = 0;
    while index < fields.len() {
        let entry = fields[index];
        index += 1;
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(Error::Invalid("git numstat entry"));
        };
        let path = if path.is_empty() {
            let Some(new) = fields.get(index + 1) else {
                return Err(Error::Invalid("git numstat rename"));
            };
            index += 2;
            bytes_path(new)
        } else {
            bytes_path(path)
        };
        stats.insert(path, line_stats(added, removed)?);
    }
    Ok(stats)
}

fn line_stats(added: &[u8], removed: &[u8]) -> Result<Option<LineStats>, Error> {
    if added == b"-" {
        return Ok(None);
    }
    Ok(Some(LineStats {
        added: number(added)?,
        removed: number(removed)?,
    }))
}

fn number(bytes: &[u8]) -> Result<usize, Error> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(Error::Invalid("git numstat number"));
    };
    let Ok(value) = text.parse() else {
        return Err(Error::Invalid("git numstat number"));
    };
    Ok(value)
}

struct SummaryBudget {
    files: usize,
    path_bytes: usize,
    bytes: u64,
    stats: LineStats,
    incomplete: bool,
}

impl SummaryBudget {
    const fn new() -> Self {
        Self {
            files: MAX_FILES,
            path_bytes: MAX_PATH_BYTES,
            bytes: MAX_SUMMARY_BYTES,
            stats: LineStats {
                added: 0,
                removed: 0,
            },
            incomplete: false,
        }
    }

    fn take(&mut self, delta: &Delta) -> bool {
        let path_bytes = [&delta.old_path, &delta.new_path]
            .into_iter()
            .flatten()
            .map(|path| path.as_os_str().len())
            .sum::<usize>();
        if self.files == 0 || path_bytes > self.path_bytes {
            self.incomplete = true;
            return false;
        }
        self.files -= 1;
        self.path_bytes -= path_bytes;
        true
    }

    const fn add(&mut self, stats: LineStats) {
        self.stats.added += stats.added;
        self.stats.removed += stats.removed;
    }
}

async fn summarize(
    repo: &Repository,
    deltas: &[Delta],
    stats: &HashMap<PathBuf, Option<LineStats>>,
    budget: &mut SummaryBudget,
) -> Result<Vec<ChangedFile>, Error> {
    let mut files = Vec::new();
    for delta in deltas {
        if !budget.take(delta) {
            break;
        }
        let (stats, incomplete) = summary_stats(repo, delta, stats, budget).await?;
        if let Some(stats) = stats {
            budget.add(stats);
        }
        files.push(delta.clone().into_changed(stats, incomplete));
    }
    Ok(files)
}

async fn summary_stats(
    repo: &Repository,
    delta: &Delta,
    stats: &HashMap<PathBuf, Option<LineStats>>,
    budget: &mut SummaryBudget,
) -> Result<(Option<LineStats>, bool), Error> {
    if delta.kind == FileKind::Conflicted {
        return Ok((None, false));
    }
    if delta.kind == FileKind::Untracked {
        let root = repo.checkout_path()?;
        let untracked = read_untracked(
            root,
            delta.key(),
            usize::try_from(budget.bytes).unwrap_or(usize::MAX),
        )
        .await?;
        budget.bytes = budget.bytes.saturating_sub(untracked.bytes as u64);
        let incomplete = untracked.limited || untracked.truncated;
        if incomplete {
            budget.incomplete = true;
            return Ok((None, true));
        }
        let stats = match untracked.content {
            DiffContent::Text(_) => untracked.stats,
            DiffContent::Binary | DiffContent::Submodule | DiffContent::Unavailable => {
                Some(LineStats::default())
            }
        };
        return Ok((stats, false));
    }
    let stats = match stats.get(delta.key()) {
        Some(Some(stats)) => Some(*stats),
        Some(None) | None => Some(LineStats::default()),
    };
    Ok((stats, false))
}

fn diff_command(repo: &Repository, stage: Stage) -> Command {
    let mut git = command(repo.open_path());
    git.args([
        "-c",
        "diff.renames=true",
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
    ]);
    if stage == Stage::Index {
        git.arg("--cached");
    }
    git
}

async fn patch(
    repo: &Repository,
    stage: Stage,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(HashMap<PathBuf, Vec<Hunk>>, bool), Error> {
    let mut git = diff_command(repo, stage);
    git.args(["-U3", "--src-prefix=a/", "--dst-prefix=b/"]);
    let (bytes, truncated) = run_limited(git, limit, cancel).await?;
    let mut parser = PatchParser::default();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if line.last() != Some(&b'\n') {
            break;
        }
        parser.line(line);
    }
    if truncated {
        parser.hunk = None;
    }
    parser.finish();
    Ok((parser.files, truncated))
}

#[derive(Debug, Default)]
struct PatchParser {
    files: HashMap<PathBuf, Vec<Hunk>>,
    old: Option<PathBuf>,
    new: Option<PathBuf>,
    hunk: Option<Hunk>,
    hunks: Vec<Hunk>,
}

impl PatchParser {
    fn line(&mut self, line: &[u8]) {
        if line.starts_with(b"diff --git ") || line.starts_with(b"diff --cc ") {
            self.finish();
            return;
        }
        if line.starts_with(b"@@") {
            self.start_hunk(line);
            return;
        }
        if line.starts_with(b"\\ No newline") {
            self.strip_newline();
            return;
        }
        if let Some(hunk) = &mut self.hunk {
            let Some(&prefix) = line.first() else {
                return;
            };
            let kind = match prefix {
                b'+' => DiffLineKind::Add,
                b'-' => DiffLineKind::Remove,
                b' ' => DiffLineKind::Context,
                _ => return,
            };
            hunk.lines
                .push((kind, String::from_utf8_lossy(&line[1..]).into_owned()));
            return;
        }
        if let Some(path) = line.strip_prefix(b"--- ") {
            self.old = side(path, b"a/");
        } else if let Some(path) = line.strip_prefix(b"+++ ") {
            self.new = side(path, b"b/");
        }
    }

    fn start_hunk(&mut self, line: &[u8]) {
        self.finish_hunk();
        if let Some(header) = parse_hunk_header(line) {
            self.hunk = Some(Hunk {
                header,
                lines: Vec::new(),
            });
        }
    }

    fn finish_hunk(&mut self) {
        if let Some(hunk) = self.hunk.take() {
            self.hunks.push(hunk);
        }
    }

    fn finish(&mut self) {
        self.finish_hunk();
        if !self.hunks.is_empty()
            && let Some(path) = self.new.take().or_else(|| self.old.take())
        {
            self.files.insert(path, std::mem::take(&mut self.hunks));
        }
        self.old = None;
        self.new = None;
        self.hunks.clear();
    }

    fn strip_newline(&mut self) {
        let Some(hunk) = &mut self.hunk else {
            return;
        };
        let Some((_, text)) = hunk.lines.last_mut() else {
            return;
        };
        if text.ends_with('\n') {
            text.truncate(text.len() - 1);
        }
    }
}

fn side(line: &[u8], prefix: &[u8]) -> Option<PathBuf> {
    let line = trim_newline(line);
    let line = line.strip_suffix(b"\t").unwrap_or(line);
    if line == b"/dev/null" {
        return None;
    }
    let path = unquote(line);
    let path = path.strip_prefix(prefix).unwrap_or(&path);
    Some(bytes_path(path))
}

fn unquote(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return bytes.to_vec();
    }
    let mut result = Vec::new();
    let mut index = 1;
    while index + 1 < bytes.len() {
        let byte = bytes[index];
        index += 1;
        if byte != b'\\' {
            result.push(byte);
            continue;
        }
        let escaped = bytes[index];
        index += 1;
        match escaped {
            b'a' => result.push(0x07),
            b'b' => result.push(0x08),
            b'f' => result.push(0x0c),
            b'n' => result.push(b'\n'),
            b'r' => result.push(b'\r'),
            b't' => result.push(b'\t'),
            b'v' => result.push(0x0b),
            b'\\' | b'"' => result.push(escaped),
            b'0'..=b'7' => {
                let value = (u32::from(escaped - b'0') << 6)
                    | (u32::from(bytes[index] - b'0') << 3)
                    | u32::from(bytes[index + 1] - b'0');
                index += 2;
                let Ok(value) = u8::try_from(value) else {
                    continue;
                };
                result.push(value);
            }
            other => result.push(other),
        }
    }
    result
}

fn parse_hunk_header(line: &[u8]) -> Option<HunkHeader> {
    let text = std::str::from_utf8(line).ok()?;
    let mut parts = text.strip_prefix("@@ -")?.split(' ');
    let (before_hunk_start, before_hunk_len) = range(parts.next()?)?;
    let (after_hunk_start, after_hunk_len) = range(parts.next()?.strip_prefix('+')?)?;
    Some(HunkHeader {
        before_hunk_start,
        before_hunk_len,
        after_hunk_start,
        after_hunk_len,
    })
}

fn range(text: &str) -> Option<(u32, u32)> {
    let (start, len) = text.split_once(',').unwrap_or((text, "1"));
    Some((start.parse().ok()?, len.parse().ok()?))
}

struct DiffBudget {
    remaining: usize,
    files: usize,
    truncated: bool,
}

impl DiffBudget {
    const fn new(max_bytes: usize) -> Self {
        Self {
            remaining: max_bytes,
            files: MAX_FILES,
            truncated: false,
        }
    }

    fn reserve(&mut self, delta: &Delta) -> bool {
        let paths = [&delta.old_path, &delta.new_path]
            .into_iter()
            .flatten()
            .map(|path| escaped_len(&path.to_string_lossy()))
            .sum::<usize>();
        if self.files == 0 || FILE_COST + paths > self.remaining {
            self.truncated = true;
            return false;
        }
        self.files -= 1;
        self.remaining -= FILE_COST + paths;
        true
    }

    fn content(&mut self, content: &mut DiffContent, incomplete: &mut bool) -> bool {
        let DiffContent::Text(hunks) = content else {
            return true;
        };
        let mut used = 0;
        for (index, hunk) in hunks.iter().enumerate() {
            let cost = hunk_cost(hunk);
            if used + cost > self.remaining {
                hunks.truncate(index);
                self.remaining -= used;
                *incomplete = true;
                self.truncated = true;
                return false;
            }
            used += cost;
        }
        self.remaining -= used;
        true
    }
}

struct Side<'a> {
    deltas: &'a [Delta],
    stats: &'a HashMap<PathBuf, Option<LineStats>>,
    patches: &'a HashMap<PathBuf, Vec<Hunk>>,
    truncated: bool,
}

async fn build_diffs(
    repo: &Repository,
    side: Side<'_>,
    budget: &mut DiffBudget,
    cancel: &CancellationToken,
) -> Result<Vec<FileDiff>, Error> {
    let mut files = Vec::new();
    for delta in side.deltas {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if side.truncated
            && !delta.is_special()
            && !side.patches.contains_key(delta.key())
            && side.stats.get(delta.key()) != Some(&None)
        {
            budget.truncated = true;
            continue;
        }
        if !budget.reserve(delta) {
            break;
        }
        let mut file = file_diff(repo, delta, side.stats, side.patches, budget.remaining).await?;
        if !budget.content(&mut file.content, &mut file.file.incomplete) {
            files.push(file);
            break;
        }
        files.push(file);
    }
    Ok(files)
}

async fn file_diff(
    repo: &Repository,
    delta: &Delta,
    stats: &HashMap<PathBuf, Option<LineStats>>,
    patches: &HashMap<PathBuf, Vec<Hunk>>,
    limit: usize,
) -> Result<FileDiff, Error> {
    let (old_mode, new_mode, content, diff_stats, incomplete) =
        if delta.kind == FileKind::Conflicted {
            (
                delta.old_mode,
                delta.new_mode,
                DiffContent::Unavailable,
                None,
                false,
            )
        } else if delta.kind == FileKind::Untracked {
            let untracked = read_untracked(repo.checkout_path()?, delta.key(), limit).await?;
            (
                None,
                Some(untracked.mode),
                untracked.content,
                untracked.stats,
                untracked.truncated,
            )
        } else if delta.is_submodule() {
            (
                delta.old_mode,
                delta.new_mode,
                DiffContent::Submodule,
                None,
                false,
            )
        } else if stats.get(delta.key()) == Some(&None) {
            (
                delta.old_mode,
                delta.new_mode,
                DiffContent::Binary,
                None,
                false,
            )
        } else {
            let hunks = patches.get(delta.key()).cloned().unwrap_or_default();
            let stats = stats.get(delta.key()).and_then(|stats| *stats);
            (
                delta.old_mode,
                delta.new_mode,
                DiffContent::Text(hunks),
                stats,
                false,
            )
        };
    Ok(FileDiff {
        file: delta.clone().into_changed(diff_stats, incomplete),
        old_mode,
        new_mode,
        content,
    })
}

struct Untracked {
    mode: u16,
    content: DiffContent,
    stats: Option<LineStats>,
    limited: bool,
    truncated: bool,
    bytes: usize,
}

impl Untracked {
    const fn binary(mode: u16, limited: bool, bytes: usize) -> Self {
        Self {
            mode,
            content: DiffContent::Binary,
            stats: None,
            limited,
            truncated: false,
            bytes,
        }
    }
}

async fn read_untracked(root: &Path, path: &Path, limit: usize) -> Result<Untracked, Error> {
    let absolute = root.join(path);
    let metadata = tokio::fs::symlink_metadata(&absolute).await?;
    if metadata.file_type().is_symlink() {
        let target = tokio::fs::read_link(&absolute).await?;
        let line = target.to_string_lossy().into_owned();
        return Ok(Untracked {
            mode: 0o120_000,
            content: text_hunk(vec![line]),
            stats: Some(LineStats {
                added: 1,
                removed: 0,
            }),
            limited: false,
            truncated: false,
            bytes: 0,
        });
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Ok(Untracked::binary(0o100_644, true, 0));
    }
    let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    let read = size.min(limit);
    let mut bytes = Vec::new();
    let file = tokio::fs::File::open(&absolute).await?;
    file.take(read as u64).read_to_end(&mut bytes).await?;
    let truncated = read < size;
    if truncated {
        bytes = complete_lines(&bytes);
    }
    if bytes.contains(&0) {
        return Ok(Untracked::binary(0o100_644, false, read));
    }
    let lines = lines(&bytes);
    let stats = (!truncated).then_some(LineStats {
        added: lines.len(),
        removed: 0,
    });
    Ok(Untracked {
        mode: 0o100_644,
        content: text_hunk(lines),
        stats,
        limited: false,
        truncated,
        bytes: read,
    })
}

fn complete_lines(bytes: &[u8]) -> Vec<u8> {
    let Some(last) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return Vec::new();
    };
    bytes[..=last].to_vec()
}

fn lines(bytes: &[u8]) -> Vec<String> {
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect()
}

fn text_hunk(lines: Vec<String>) -> DiffContent {
    if lines.is_empty() {
        return DiffContent::Text(Vec::new());
    }
    DiffContent::Text(vec![Hunk {
        header: HunkHeader {
            before_hunk_start: 0,
            before_hunk_len: 0,
            after_hunk_start: 1,
            after_hunk_len: u32::try_from(lines.len()).unwrap_or(u32::MAX),
        },
        lines: lines
            .into_iter()
            .map(|line| (DiffLineKind::Add, line))
            .collect(),
    }])
}

fn hunk_cost(hunk: &Hunk) -> usize {
    HUNK_COST
        + hunk
            .lines
            .iter()
            .map(|(_, line)| LINE_COST + escaped_len(line))
            .sum::<usize>()
}

fn escaped_len(text: &str) -> usize {
    text.bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\t' | b'\r' | b'\n' | 8 | 12 => 2,
            0..=31 => 6,
            _ => 1,
        })
        .sum()
}
