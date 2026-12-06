//! Checkout changes and diffs from Git's unified patch output.

use std::path::{Path, PathBuf};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, bytes_path, command, run_limited, trim_newline};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SUMMARY_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILES: usize = 1_000;
const HUNK_COST: usize = 112;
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

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Changes {
    pub staged: Vec<ChangedFile>,
    pub unstaged: Vec<ChangedFile>,
    pub stats: LineStats,
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub old_path: Option<PathBuf>,
    pub new_path: Option<PathBuf>,
    pub kind: FileKind,
    pub incomplete: bool,
    pub stats: Option<LineStats>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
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

pub async fn changes(repo: &Repository, cancel: &CancellationToken) -> Result<Changes, Error> {
    if repo.identity.checkout.is_none() {
        return Ok(Changes::default());
    }
    let (staged, staged_truncated) = tracked(repo, Stage::Index, MAX_SUMMARY_BYTES, cancel).await?;
    let (unstaged, unstaged_truncated) =
        tracked(repo, Stage::Worktree, MAX_SUMMARY_BYTES, cancel).await?;
    let mut files = MAX_FILES;
    let mut incomplete = staged_truncated || unstaged_truncated;
    let mut staged = summarize(staged, &mut files, &mut incomplete);
    let mut unstaged = summarize(unstaged, &mut files, &mut incomplete);
    let root = repo.checkout_path()?;
    let mut bytes = MAX_SUMMARY_BYTES;
    for path in untracked_paths(repo, cancel).await? {
        if files == 0 {
            incomplete = true;
            break;
        }
        files -= 1;
        let read = read_untracked(root, &path, bytes).await?;
        bytes = bytes.saturating_sub(read.bytes);
        let incomplete_file = read.limited || read.truncated;
        incomplete |= incomplete_file;
        unstaged.push(ChangedFile {
            old_path: None,
            new_path: Some(path),
            kind: FileKind::Untracked,
            incomplete: incomplete_file,
            stats: if incomplete_file { None } else { read.stats },
        });
    }
    sort_changes(&mut staged);
    sort_changes(&mut unstaged);
    let stats = staged
        .iter()
        .chain(&unstaged)
        .filter_map(|file| file.stats)
        .fold(LineStats::default(), |mut total, stats| {
            total.added += stats.added;
            total.removed += stats.removed;
            total
        });
    Ok(Changes {
        staged,
        unstaged,
        stats,
        incomplete,
    })
}

pub async fn diff(
    repo: &Repository,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Diff, Error> {
    if repo.identity.checkout.is_none() {
        return Ok(Diff::default());
    }
    let (staged, staged_truncated) = tracked(repo, Stage::Index, max_bytes, cancel).await?;
    let (unstaged, unstaged_truncated) = tracked(repo, Stage::Worktree, max_bytes, cancel).await?;
    let mut files = MAX_FILES;
    let mut budget = Budget::new(max_bytes);
    let mut truncated = staged_truncated || unstaged_truncated;
    let mut staged_diffs = Vec::new();
    for entry in staged {
        if files == 0 {
            truncated = true;
            break;
        }
        files -= 1;
        push(entry, &mut budget, &mut staged_diffs, &mut truncated);
    }
    let mut unstaged_diffs = Vec::new();
    for entry in unstaged {
        if files == 0 {
            truncated = true;
            break;
        }
        files -= 1;
        push(entry, &mut budget, &mut unstaged_diffs, &mut truncated);
    }
    let root = repo.checkout_path()?;
    for path in untracked_paths(repo, cancel).await? {
        if files == 0 {
            truncated = true;
            break;
        }
        files -= 1;
        let read = read_untracked(root, &path, budget.remaining).await?;
        let entry = Parsed {
            old_path: None,
            new_path: Some(path),
            old_mode: None,
            new_mode: Some(read.mode),
            kind: FileKind::Untracked,
            content: read.content,
            stats: read.stats,
            incomplete: read.truncated,
        };
        push(entry, &mut budget, &mut unstaged_diffs, &mut truncated);
    }
    sort_diffs(&mut staged_diffs);
    sort_diffs(&mut unstaged_diffs);
    Ok(Diff {
        staged: staged_diffs,
        unstaged: unstaged_diffs,
        truncated,
    })
}

fn summarize(entries: Vec<Parsed>, files: &mut usize, incomplete: &mut bool) -> Vec<ChangedFile> {
    let mut changes = Vec::new();
    for entry in entries {
        if *files == 0 {
            *incomplete = true;
            break;
        }
        *files -= 1;
        changes.push(entry.into_changed());
    }
    changes
}

struct Budget {
    remaining: usize,
}

impl Budget {
    const fn new(remaining: usize) -> Self {
        Self { remaining }
    }

    fn take(&mut self, hunks: &mut Vec<Hunk>) -> bool {
        let mut used = 0;
        for (index, hunk) in hunks.iter().enumerate() {
            let cost = hunk_cost(hunk);
            if used + cost > self.remaining {
                hunks.truncate(index);
                self.remaining -= used;
                return false;
            }
            used += cost;
        }
        self.remaining -= used;
        true
    }
}

fn push(entry: Parsed, budget: &mut Budget, out: &mut Vec<FileDiff>, truncated: &mut bool) {
    let mut entry = entry;
    if let DiffContent::Text(hunks) = &mut entry.content
        && !budget.take(hunks)
    {
        entry.incomplete = true;
        *truncated = true;
    }
    out.push(entry.into_diff());
}

fn sort_changes(files: &mut [ChangedFile]) {
    files.sort_by(|a, b| path(a).cmp(path(b)));
}

fn sort_diffs(files: &mut [FileDiff]) {
    files.sort_by(|a, b| path(&a.file).cmp(path(&b.file)));
}

fn path(file: &ChangedFile) -> &Path {
    file.new_path
        .as_deref()
        .or(file.old_path.as_deref())
        .unwrap_or_else(|| Path::new(""))
}

#[derive(Debug)]
struct Parsed {
    old_path: Option<PathBuf>,
    new_path: Option<PathBuf>,
    old_mode: Option<u16>,
    new_mode: Option<u16>,
    kind: FileKind,
    content: DiffContent,
    stats: Option<LineStats>,
    incomplete: bool,
}

impl Parsed {
    fn into_changed(self) -> ChangedFile {
        ChangedFile {
            old_path: self.old_path,
            new_path: self.new_path,
            kind: self.kind,
            incomplete: self.incomplete,
            stats: self.stats,
        }
    }

    fn into_diff(self) -> FileDiff {
        let Self {
            old_path,
            new_path,
            old_mode,
            new_mode,
            kind,
            content,
            stats,
            incomplete,
        } = self;
        FileDiff {
            file: ChangedFile {
                old_path,
                new_path,
                kind,
                incomplete,
                stats,
            },
            old_mode,
            new_mode,
            content,
        }
    }
}

async fn tracked(
    repo: &Repository,
    stage: Stage,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<Parsed>, bool), Error> {
    let git = diff_command(repo, stage);
    let (bytes, truncated) = run_limited(git, limit, cancel).await?;
    let mut parser = Parser::default();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if line.last() != Some(&b'\n') {
            break;
        }
        parser.line(line);
    }
    parser.finish();
    if truncated && let Some(last) = parser.files.last_mut() {
        last.incomplete = true;
        last.stats = None;
    }
    Ok((parser.files, truncated))
}

fn diff_command(repo: &Repository, stage: Stage) -> Command {
    let mut git = command(repo.open_path());
    git.args([
        "-c",
        "core.quotePath=false",
        "-c",
        "diff.renames=true",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-U3",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    if stage == Stage::Index {
        git.arg("--cached");
    }
    git
}

async fn untracked_paths(
    repo: &Repository,
    cancel: &CancellationToken,
) -> Result<Vec<PathBuf>, Error> {
    let mut git = command(repo.open_path());
    git.args(["ls-files", "-z", "--others", "--exclude-standard"]);
    let output = crate::run(git, cancel).await?;
    Ok(output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(bytes_path)
        .collect())
}

#[derive(Debug, Default)]
struct Parser {
    files: Vec<Parsed>,
    old: Option<PathBuf>,
    new: Option<PathBuf>,
    old_mode: Option<u16>,
    new_mode: Option<u16>,
    kind_hint: Option<FileKind>,
    binary: bool,
    hunks: Vec<Hunk>,
    hunk: Option<Hunk>,
    started: bool,
}

impl Parser {
    fn line(&mut self, line: &[u8]) {
        if line.starts_with(b"diff --git ") {
            self.finish();
            self.started = true;
            (self.old, self.new) = diff_paths(&line[11..]);
            return;
        }
        if let Some(path) = line.strip_prefix(b"diff --cc ") {
            self.finish();
            self.started = true;
            self.kind_hint = Some(FileKind::Conflicted);
            self.new = Some(bytes_path(&unquote(trim_newline(path))));
            return;
        }
        if !self.started {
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
        self.meta(line);
    }

    fn meta(&mut self, line: &[u8]) {
        if let Some(path) = line.strip_prefix(b"--- ") {
            self.old = side_or_null(path, b"a/");
        } else if let Some(path) = line.strip_prefix(b"+++ ") {
            self.new = side_or_null(path, b"b/");
        } else if let Some(value) = line.strip_prefix(b"new file mode ") {
            self.kind_hint = Some(FileKind::Added);
            self.new_mode = parse_mode(value);
        } else if let Some(value) = line.strip_prefix(b"deleted file mode ") {
            self.kind_hint = Some(FileKind::Deleted);
            self.old_mode = parse_mode(value);
        } else if let Some(value) = line.strip_prefix(b"old mode ") {
            self.old_mode = parse_mode(value);
        } else if let Some(value) = line.strip_prefix(b"new mode ") {
            self.new_mode = parse_mode(value);
        } else if let Some(rest) = line.strip_prefix(b"index ") {
            self.index_mode(rest);
        } else if let Some(path) = line.strip_prefix(b"rename from ") {
            self.kind_hint = Some(FileKind::Renamed);
            self.old = Some(bytes_path(&unquote(trim_newline(path))));
        } else if let Some(path) = line.strip_prefix(b"rename to ") {
            self.kind_hint = Some(FileKind::Renamed);
            self.new = Some(bytes_path(&unquote(trim_newline(path))));
        } else if let Some(path) = line.strip_prefix(b"copy from ") {
            self.kind_hint = Some(FileKind::Copied);
            self.old = Some(bytes_path(&unquote(trim_newline(path))));
        } else if let Some(path) = line.strip_prefix(b"copy to ") {
            self.kind_hint = Some(FileKind::Copied);
            self.new = Some(bytes_path(&unquote(trim_newline(path))));
        } else if line.starts_with(b"Binary files ") {
            self.binary = true;
        }
    }

    fn index_mode(&mut self, rest: &[u8]) {
        let Some(token) = rest.split(|byte| *byte == b' ').next_back() else {
            return;
        };
        let Some(mode) = parse_mode(token) else {
            return;
        };
        self.old_mode.get_or_insert(mode);
        self.new_mode.get_or_insert(mode);
    }

    fn start_hunk(&mut self, line: &[u8]) {
        self.finish_hunk();
        if self.kind_hint == Some(FileKind::Conflicted) {
            return;
        }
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

    fn finish(&mut self) {
        self.finish_hunk();
        if !self.started {
            return;
        }
        let created = self.kind_hint == Some(FileKind::Added);
        let deleted = self.kind_hint == Some(FileKind::Deleted);
        let old = (!created).then(|| self.old.clone()).flatten();
        let new = (!deleted).then(|| self.new.clone()).flatten();
        if old.is_none() && new.is_none() {
            self.reset();
            return;
        }
        let kind = self.kind();
        let content = if self.kind_hint == Some(FileKind::Conflicted) {
            DiffContent::Unavailable
        } else if self.binary {
            DiffContent::Binary
        } else if self.submodule() {
            DiffContent::Submodule
        } else {
            DiffContent::Text(std::mem::take(&mut self.hunks))
        };
        let stats = match &content {
            DiffContent::Text(hunks) => Some(count(hunks)),
            DiffContent::Binary | DiffContent::Submodule | DiffContent::Unavailable => None,
        };
        self.files.push(Parsed {
            old_path: old,
            new_path: new,
            old_mode: self.old_mode,
            new_mode: self.new_mode,
            kind,
            content,
            stats,
            incomplete: false,
        });
        self.reset();
    }

    fn kind(&self) -> FileKind {
        self.kind_hint.unwrap_or_else(|| {
            if type_changed(self.old_mode, self.new_mode) {
                FileKind::TypeChanged
            } else {
                FileKind::Modified
            }
        })
    }

    fn submodule(&self) -> bool {
        self.old_mode.is_some_and(is_commit) || self.new_mode.is_some_and(is_commit)
    }

    fn reset(&mut self) {
        self.old = None;
        self.new = None;
        self.old_mode = None;
        self.new_mode = None;
        self.kind_hint = None;
        self.binary = false;
        self.hunks.clear();
        self.hunk = None;
        self.started = false;
    }
}

const fn is_commit(mode: u16) -> bool {
    mode & 0o170_000 == 0o160_000
}

const fn type_changed(old: Option<u16>, new: Option<u16>) -> bool {
    matches!((old, new), (Some(old), Some(new)) if old & 0o170_000 != new & 0o170_000)
}

fn count(hunks: &[Hunk]) -> LineStats {
    let mut stats = LineStats::default();
    for line in hunks.iter().flat_map(|hunk| &hunk.lines) {
        match line.0 {
            DiffLineKind::Add => stats.added += 1,
            DiffLineKind::Remove => stats.removed += 1,
            DiffLineKind::Context => {}
        }
    }
    stats
}

fn diff_paths(rest: &[u8]) -> (Option<PathBuf>, Option<PathBuf>) {
    let rest = trim_newline(rest);
    let separator = rest
        .windows(4)
        .rposition(|window| window == b" \"b/")
        .or_else(|| rest.windows(3).rposition(|window| window == b" b/"));
    let Some(separator) = separator else {
        return (None, None);
    };
    (
        Some(side(&rest[..separator], b"a/")),
        Some(side(&rest[separator + 1..], b"b/")),
    )
}

fn side_or_null(bytes: &[u8], prefix: &[u8]) -> Option<PathBuf> {
    let bytes = trim_newline(bytes);
    if bytes == b"/dev/null" {
        return None;
    }
    Some(side(bytes, prefix))
}

fn side(bytes: &[u8], prefix: &[u8]) -> PathBuf {
    let bytes = unquote(trim_newline(bytes));
    bytes_path(bytes.strip_prefix(prefix).unwrap_or(&bytes))
}

fn parse_mode(bytes: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(trim_newline(bytes)).ok()?;
    u16::from_str_radix(text, 8).ok()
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

fn hunk_cost(hunk: &Hunk) -> usize {
    HUNK_COST
        + hunk
            .lines
            .iter()
            .map(|(_, text)| LINE_COST + escaped_len(text))
            .sum::<usize>()
}

fn escaped_len(text: &str) -> usize {
    text.chars()
        .map(|character| match character {
            '"' | '\\' | '\t' | '\r' | '\n' | '\u{8}' | '\u{c}' => 2,
            character if (character as u32) < 0x20 => 6,
            _ => 1,
        })
        .sum()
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
    use tokio::io::AsyncReadExt as _;
    let absolute = root.join(path);
    let metadata = tokio::fs::symlink_metadata(&absolute).await?;
    if metadata.file_type().is_symlink() {
        let target = tokio::fs::read_link(&absolute).await?;
        return Ok(Untracked {
            mode: 0o120_000,
            content: DiffContent::Text(vec![Hunk {
                header: HunkHeader {
                    before_hunk_start: 0,
                    before_hunk_len: 0,
                    after_hunk_start: 1,
                    after_hunk_len: 1,
                },
                lines: vec![(DiffLineKind::Add, target.to_string_lossy().into_owned())],
            }]),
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
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] != b'\n' {
        end -= 1;
    }
    bytes[..end].to_vec()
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
    let after_hunk_len = u32::try_from(lines.len()).unwrap_or(u32::MAX);
    DiffContent::Text(vec![Hunk {
        header: HunkHeader {
            before_hunk_start: 0,
            before_hunk_len: 0,
            after_hunk_start: 1,
            after_hunk_len,
        },
        lines: lines
            .into_iter()
            .map(|line| (DiffLineKind::Add, line))
            .collect(),
    }])
}
