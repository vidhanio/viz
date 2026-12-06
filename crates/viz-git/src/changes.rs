//! Checkout changes and diffs from Git's machine-readable output.

use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, bytes_path, command, run, run_limited};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SUMMARY_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILES: usize = 1_000;
const FILE_COST: usize = 192;
const CHANGE_COST: usize = 128;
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

#[derive(Debug)]
struct FileLimit {
    remaining: usize,
    cut: bool,
}

impl FileLimit {
    const fn new() -> Self {
        Self {
            remaining: MAX_FILES,
            cut: false,
        }
    }

    const fn take(&mut self) -> bool {
        if self.remaining == 0 {
            self.cut = true;
            return false;
        }
        self.remaining -= 1;
        true
    }
}

impl Repository {
    /// Staged and unstaged changes within `max_bytes` of encoded paths and
    /// metadata.
    ///
    /// # Errors
    /// Returns an error when Git cannot report status or diffs.
    pub async fn changes(
        &self,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Changes, Error> {
        if self.identity.checkout.is_none() {
            return Ok(Changes::default());
        }
        if max_bytes == 0 {
            return Ok(Changes {
                incomplete: true,
                ..Changes::default()
            });
        }
        let status = read_status(self, cancel).await?;
        let conflicts = conflict_paths(&status);
        let (staged_raw, mut staged_patches) =
            tracked(self, Stage::Index, &conflicts, MAX_SUMMARY_BYTES, cancel).await?;
        let (unstaged_raw, mut unstaged_patches) =
            tracked(self, Stage::Worktree, &conflicts, MAX_SUMMARY_BYTES, cancel).await?;
        let mut budget = Budget::new(max_bytes);
        let mut limit = FileLimit::new();
        let mut staged =
            collect_tracked_changes(staged_raw, &mut staged_patches, &mut budget, &mut limit);
        let mut unstaged =
            collect_tracked_changes(unstaged_raw, &mut unstaged_patches, &mut budget, &mut limit);
        collect_status_changes(
            self.checkout_path()?,
            status,
            &mut budget,
            &mut limit,
            &mut unstaged,
        )
        .await?;
        let incomplete = staged_patches.truncated || unstaged_patches.truncated || limit.cut;
        sort_changes(&mut staged);
        sort_changes(&mut unstaged);
        let line_stats = staged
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
            stats: line_stats,
            incomplete,
        })
    }

    /// Staged and unstaged patches within `max_bytes` of encoded paths,
    /// metadata, and hunks. Only whole hunks are kept.
    ///
    /// # Errors
    /// Returns an error when Git cannot report status or diffs.
    pub async fn diff(&self, max_bytes: usize, cancel: &CancellationToken) -> Result<Diff, Error> {
        if self.identity.checkout.is_none() {
            return Ok(Diff::default());
        }
        if max_bytes == 0 {
            return Ok(Diff {
                truncated: true,
                ..Diff::default()
            });
        }
        let status = read_status(self, cancel).await?;
        let conflicts = conflict_paths(&status);
        let (staged_raw, mut staged_patches) =
            tracked(self, Stage::Index, &conflicts, max_bytes, cancel).await?;
        let (unstaged_raw, mut unstaged_patches) =
            tracked(self, Stage::Worktree, &conflicts, max_bytes, cancel).await?;
        let mut budget = Budget::new(max_bytes);
        let mut limit = FileLimit::new();
        let mut staged =
            collect_tracked_diffs(staged_raw, &mut staged_patches, &mut budget, &mut limit);
        let mut unstaged =
            collect_tracked_diffs(unstaged_raw, &mut unstaged_patches, &mut budget, &mut limit);
        collect_status_diffs(
            self.checkout_path()?,
            status,
            &mut budget,
            &mut limit,
            &mut unstaged,
        )
        .await?;
        let truncated = staged_patches.truncated || unstaged_patches.truncated || limit.cut;
        sort_diffs(&mut staged);
        sort_diffs(&mut unstaged);
        Ok(Diff {
            staged,
            unstaged,
            truncated,
        })
    }
}

fn conflict_paths(status: &Status) -> HashSet<PathBuf> {
    status
        .conflicts
        .iter()
        .map(|conflict| conflict.path.clone())
        .collect()
}

fn collect_tracked_changes(
    raw: Vec<RawFile>,
    patches: &mut Patches,
    budget: &mut Budget,
    limit: &mut FileLimit,
) -> Vec<ChangedFile> {
    let mut out = Vec::new();
    for file in raw {
        if !limit.take() {
            break;
        }
        let file = attach(file, patches, &mut limit.cut).file;
        if !push_changed(file, budget, &mut out) {
            limit.cut = true;
            break;
        }
    }
    out
}

async fn collect_status_changes(
    root: &Path,
    status: Status,
    budget: &mut Budget,
    limit: &mut FileLimit,
    out: &mut Vec<ChangedFile>,
) -> Result<(), Error> {
    for conflict in status.conflicts {
        if !limit.take() {
            break;
        }
        if !push_changed(conflict.into_changed(), budget, out) {
            limit.cut = true;
            break;
        }
    }
    for entry in status.untracked {
        if !limit.take() {
            break;
        }
        if !push_untracked_change(root, entry, budget, out, &mut limit.cut).await? {
            break;
        }
    }
    Ok(())
}

fn collect_tracked_diffs(
    raw: Vec<RawFile>,
    patches: &mut Patches,
    budget: &mut Budget,
    limit: &mut FileLimit,
) -> Vec<FileDiff> {
    let mut out = Vec::new();
    for raw in raw {
        if !limit.take() {
            break;
        }
        let entry = attach(raw, patches, &mut limit.cut);
        if !push_diff(entry, budget, &mut out, &mut limit.cut) {
            break;
        }
    }
    out
}

async fn collect_status_diffs(
    root: &Path,
    status: Status,
    budget: &mut Budget,
    limit: &mut FileLimit,
    out: &mut Vec<FileDiff>,
) -> Result<(), Error> {
    for conflict in status.conflicts {
        if !limit.take() {
            break;
        }
        if !push_diff(conflict.into_diff(), budget, out, &mut limit.cut) {
            break;
        }
    }
    for entry in status.untracked {
        if !limit.take() {
            break;
        }
        if !push_untracked_diff(root, entry, budget, out, &mut limit.cut).await? {
            break;
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Status {
    conflicts: Vec<Conflict>,
    untracked: Vec<UntrackedEntry>,
}

#[derive(Debug)]
struct Conflict {
    path: PathBuf,
    old_mode: Option<u16>,
    new_mode: Option<u16>,
}

impl Conflict {
    fn into_changed(self) -> ChangedFile {
        ChangedFile {
            old_path: Some(self.path.clone()),
            new_path: Some(self.path),
            kind: FileKind::Conflicted,
            incomplete: false,
            stats: None,
        }
    }

    fn into_diff(self) -> FileDiff {
        FileDiff {
            old_mode: self.old_mode,
            new_mode: self.new_mode,
            content: DiffContent::Unavailable,
            file: self.into_changed(),
        }
    }
}

#[derive(Debug)]
struct UntrackedEntry {
    path: PathBuf,
    directory: bool,
}

async fn read_status(repo: &Repository, cancel: &CancellationToken) -> Result<Status, Error> {
    let mut git = command(repo.open_path());
    git.args([
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=all",
        "--no-renames",
    ]);
    let output = run(git, cancel).await?;
    parse_status(&output)
}

fn parse_status(output: &[u8]) -> Result<Status, Error> {
    let mut status = Status::default();
    for record in output.split(|byte| *byte == 0) {
        if let Some(rest) = record.strip_prefix(b"u ") {
            let fields = rest.splitn(10, |byte| *byte == b' ').collect::<Vec<_>>();
            if fields.len() != 10 {
                return Err(Error::Invalid("git status output"));
            }
            status.conflicts.push(Conflict {
                old_mode: mode(fields[3])?,
                new_mode: mode(fields[5])?,
                path: bytes_path(fields[9]),
            });
        } else if let Some(path) = record.strip_prefix(b"? ") {
            let (path, directory) = path
                .strip_suffix(b"/")
                .map_or((path, false), |path| (path, true));
            status.untracked.push(UntrackedEntry {
                path: bytes_path(path),
                directory,
            });
        }
    }
    Ok(status)
}

#[derive(Debug)]
struct RawFile {
    old_path: Option<PathBuf>,
    new_path: Option<PathBuf>,
    old_mode: Option<u16>,
    new_mode: Option<u16>,
    kind: FileKind,
    sections: usize,
}

async fn tracked(
    repo: &Repository,
    stage: Stage,
    conflicts: &HashSet<PathBuf>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<RawFile>, Patches), Error> {
    let mut git = diff_command(repo, stage);
    git.args([
        "--raw",
        "--patch",
        "-z",
        "--submodule=short",
        "-U3",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    let (output, truncated) = run_limited(git, limit, cancel).await?;
    parse_tracked(&output, truncated, conflicts)
}

fn diff_command(repo: &Repository, stage: Stage) -> Command {
    let mut git = command(repo.open_path());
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
    ]);
    match stage {
        Stage::Index => {
            git.args(["-c", "diff.renames=true", "diff", "--cached"]);
        }
        Stage::Worktree => {
            // An unstaged rename is a deletion plus an untracked file, just as
            // `git status` reports it.
            git.args(["diff", "--no-renames"]);
        }
    }
    git.args(["--no-ext-diff", "--no-textconv", "--no-relative"]);
    git
}

fn parse_tracked(
    output: &[u8],
    truncated: bool,
    conflicts: &HashSet<PathBuf>,
) -> Result<(Vec<RawFile>, Patches), Error> {
    let (raw_output, patch_output) = split_tracked(output);
    let (files, raw_incomplete) = parse_raw(raw_output, conflicts, truncated)?;
    let mut patches = parse_patch(patch_output, truncated);
    patches.truncated |=
        truncated || raw_incomplete || (!files.is_empty() && patches.sections.is_empty());
    Ok((files, patches))
}

fn split_tracked(output: &[u8]) -> (&[u8], &[u8]) {
    let Some(index) = output.windows(2).position(|pair| pair == b"\0\0") else {
        return (output, &[]);
    };
    (&output[..=index], &output[index + 2..])
}

fn parse_raw(
    output: &[u8],
    conflicts: &HashSet<PathBuf>,
    output_truncated: bool,
) -> Result<(Vec<RawFile>, bool), Error> {
    let mut fields = RawFields::new(output);
    let mut files = Vec::new();
    let mut incomplete = false;
    while let Some(meta) = fields.next() {
        let Ok(meta) = raw_meta(meta) else {
            if output_truncated {
                incomplete = true;
                break;
            }
            return Err(Error::Invalid("git diff --raw output"));
        };
        let Some(first) = fields.next().filter(|path| !path.is_empty()) else {
            if output_truncated {
                incomplete = true;
                break;
            }
            return Err(Error::Invalid("git diff --raw output"));
        };
        let paths = match raw_paths(meta.letter, first, &mut fields) {
            Ok(Some(paths)) => paths,
            Ok(None) => continue,
            Err(error) => {
                if output_truncated {
                    incomplete = true;
                    break;
                }
                return Err(error);
            }
        };
        if paths
            .old
            .as_ref()
            .is_some_and(|path| conflicts.contains(path))
            || paths
                .new
                .as_ref()
                .is_some_and(|path| conflicts.contains(path))
        {
            continue;
        }
        files.push(raw_file(&meta, paths)?);
    }
    if !fields.is_empty() {
        if !output_truncated {
            return Err(Error::Invalid("git diff --raw output"));
        }
        incomplete = true;
    }
    Ok((files, incomplete))
}

struct RawFields<'a> {
    remaining: &'a [u8],
}

impl<'a> RawFields<'a> {
    const fn new(output: &'a [u8]) -> Self {
        Self { remaining: output }
    }

    const fn is_empty(&self) -> bool {
        self.remaining.is_empty()
    }
}

impl<'a> Iterator for RawFields<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        let end = self.remaining.iter().position(|byte| *byte == 0)?;
        let field = &self.remaining[..end];
        self.remaining = &self.remaining[end + 1..];
        Some(field)
    }
}

fn raw_file(meta: &RawMeta<'_>, paths: RawPaths) -> Result<RawFile, Error> {
    let kind = match meta.letter {
        b'A' => FileKind::Added,
        b'D' => FileKind::Deleted,
        b'M' => FileKind::Modified,
        b'R' => FileKind::Renamed,
        b'C' => FileKind::Copied,
        b'T' => FileKind::TypeChanged,
        _ => FileKind::Other,
    };
    Ok(RawFile {
        old_path: paths.old,
        new_path: paths.new,
        old_mode: mode(meta.old_mode)?,
        new_mode: mode(meta.new_mode)?,
        kind,
        sections: usize::from(meta.letter == b'T') + 1,
    })
}

struct RawMeta<'a> {
    old_mode: &'a [u8],
    new_mode: &'a [u8],
    letter: u8,
}

fn raw_meta(meta: &[u8]) -> Result<RawMeta<'_>, Error> {
    let Some(meta) = meta.strip_prefix(b":") else {
        return Err(Error::Invalid("git diff --raw output"));
    };
    let mut parts = meta.splitn(5, |byte| *byte == b' ');
    let old_mode = parts
        .next()
        .ok_or(Error::Invalid("git diff --raw output"))?;
    let new_mode = parts
        .next()
        .ok_or(Error::Invalid("git diff --raw output"))?;
    parts
        .next()
        .ok_or(Error::Invalid("git diff --raw output"))?;
    parts
        .next()
        .ok_or(Error::Invalid("git diff --raw output"))?;
    let status = parts
        .next()
        .ok_or(Error::Invalid("git diff --raw output"))?;
    let letter = *status
        .first()
        .ok_or(Error::Invalid("git diff --raw output"))?;
    Ok(RawMeta {
        old_mode,
        new_mode,
        letter,
    })
}

struct RawPaths {
    old: Option<PathBuf>,
    new: Option<PathBuf>,
}

fn raw_paths<'a>(
    letter: u8,
    first: &'a [u8],
    fields: &mut impl Iterator<Item = &'a [u8]>,
) -> Result<Option<RawPaths>, Error> {
    Ok(match letter {
        b'A' => Some(RawPaths {
            old: None,
            new: Some(bytes_path(first)),
        }),
        b'D' => Some(RawPaths {
            old: Some(bytes_path(first)),
            new: None,
        }),
        b'R' | b'C' => {
            let second = fields
                .next()
                .filter(|path| !path.is_empty())
                .ok_or(Error::Invalid("git diff --raw output"))?;
            Some(RawPaths {
                old: Some(bytes_path(first)),
                new: Some(bytes_path(second)),
            })
        }
        b'U' => None,
        _ => {
            let path = bytes_path(first);
            Some(RawPaths {
                old: Some(path.clone()),
                new: Some(path),
            })
        }
    })
}

#[derive(Debug)]
struct Patches {
    sections: VecDeque<InProgressPatch>,
    truncated: bool,
}

impl Patches {
    fn take(&mut self, raw: &RawFile) -> (Vec<InProgressPatch>, bool) {
        let mut taken = Vec::with_capacity(raw.sections);
        for _ in 0..raw.sections {
            let Some(section) = self.sections.pop_front() else {
                self.truncated = true;
                break;
            };
            if !patch_header_matches(&section.header, raw) {
                self.sections.push_front(section);
                self.truncated = true;
                break;
            }
            taken.push(section);
        }
        let complete = taken.len() == raw.sections;
        if !complete {
            self.truncated = true;
        }
        (taken, complete)
    }
}

#[derive(Debug, Default)]
struct InProgressPatch {
    header: Vec<u8>,
    hunks: Vec<Hunk>,
    hunk: Option<PendingHunk>,
    binary: bool,
    incomplete: bool,
}

#[derive(Debug)]
struct PendingHunk {
    hunk: Hunk,
    before_lines: u32,
    after_lines: u32,
}

impl InProgressPatch {
    fn line(&mut self, line: &[u8]) {
        if line.starts_with(b"@@") {
            self.finish_hunk();
            if let Some(header) = parse_hunk_header(line) {
                self.hunk = Some(PendingHunk {
                    hunk: Hunk {
                        header,
                        lines: Vec::new(),
                    },
                    before_lines: 0,
                    after_lines: 0,
                });
            } else {
                self.incomplete = true;
            }
            return;
        }
        if line.starts_with(b"\\") {
            return;
        }
        let Some(pending) = &mut self.hunk else {
            self.binary |= line.starts_with(b"Binary files ");
            return;
        };
        let Some(prefix) = line.first() else {
            return;
        };
        let kind = match prefix {
            b'+' => {
                pending.after_lines = pending.after_lines.saturating_add(1);
                DiffLineKind::Add
            }
            b'-' => {
                pending.before_lines = pending.before_lines.saturating_add(1);
                DiffLineKind::Remove
            }
            b' ' => {
                pending.before_lines = pending.before_lines.saturating_add(1);
                pending.after_lines = pending.after_lines.saturating_add(1);
                DiffLineKind::Context
            }
            _ => return,
        };
        pending
            .hunk
            .lines
            .push((kind, String::from_utf8_lossy(&line[1..]).into_owned()));
    }

    fn finish_hunk(&mut self) {
        let Some(pending) = self.hunk.take() else {
            return;
        };
        let header = pending.hunk.header;
        if pending.before_lines == header.before_hunk_len
            && pending.after_lines == header.after_hunk_len
        {
            self.hunks.push(pending.hunk);
        } else {
            self.incomplete = true;
        }
    }
}

#[derive(Debug, Default)]
struct PatchParser {
    current: Option<InProgressPatch>,
    sections: Vec<InProgressPatch>,
}

impl PatchParser {
    fn line(&mut self, line: &[u8]) {
        if line.starts_with(b"diff --git ") {
            self.finish(false);
            self.current = Some(InProgressPatch {
                header: line_without_newline(line).to_vec(),
                ..InProgressPatch::default()
            });
            return;
        }
        if line.starts_with(b"diff --cc ") || line.starts_with(b"diff --combined ") {
            self.finish(false);
            return;
        }
        if let Some(patch) = &mut self.current {
            patch.line(line);
        }
    }

    fn finish(&mut self, truncated: bool) {
        let Some(mut patch) = self.current.take() else {
            return;
        };
        patch.finish_hunk();
        patch.incomplete |= truncated;
        self.sections.push(patch);
    }
}

fn parse_patch(output: &[u8], truncated: bool) -> Patches {
    let mut parser = PatchParser::default();
    for line in output.split_inclusive(|byte| *byte == b'\n') {
        if truncated && !line.ends_with(b"\n") {
            break;
        }
        parser.line(line);
    }
    parser.finish(truncated);
    Patches {
        sections: parser.sections.into(),
        truncated,
    }
}

fn line_without_newline(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

fn display_paths(raw: &RawFile) -> Option<(&Path, &Path)> {
    match (raw.old_path.as_deref(), raw.new_path.as_deref()) {
        (Some(old), Some(new)) => Some((old, new)),
        (Some(old), None) => Some((old, old)),
        (None, Some(new)) => Some((new, new)),
        (None, None) => None,
    }
}

fn patch_header_matches(header: &[u8], raw: &RawFile) -> bool {
    let Some((old, new)) = display_paths(raw) else {
        return false;
    };
    let old_plain = prefixed_path(b"a/", old);
    let new_plain = prefixed_path(b"b/", new);
    let old_quoted = quote_path(&old_plain);
    let new_quoted = quote_path(&new_plain);
    [
        patch_header(&old_plain, &new_plain),
        patch_header(&old_quoted, &new_plain),
        patch_header(&old_plain, &new_quoted),
        patch_header(&old_quoted, &new_quoted),
    ]
    .iter()
    .any(|candidate| candidate == header)
}

fn prefixed_path(prefix: &[u8], path: &Path) -> Vec<u8> {
    let mut prefixed = prefix.to_vec();
    prefixed.extend_from_slice(path.as_os_str().as_encoded_bytes());
    prefixed
}

fn patch_header(old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut header = b"diff --git ".to_vec();
    header.extend_from_slice(old);
    header.push(b' ');
    header.extend_from_slice(new);
    header
}

fn quote_path(path: &[u8]) -> Vec<u8> {
    if !path.iter().any(|byte| needs_quote(*byte)) {
        return path.to_vec();
    }
    let mut quoted = vec![b'"'];
    for &byte in path {
        match byte {
            b'"' => quoted.extend_from_slice(b"\\\""),
            b'\\' => quoted.extend_from_slice(b"\\\\"),
            0x07 => quoted.extend_from_slice(b"\\a"),
            0x08 => quoted.extend_from_slice(b"\\b"),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            b'\n' => quoted.extend_from_slice(b"\\n"),
            0x0b => quoted.extend_from_slice(b"\\v"),
            0x0c => quoted.extend_from_slice(b"\\f"),
            b'\r' => quoted.extend_from_slice(b"\\r"),
            byte if byte < 0x20 || byte == 0x7f => {
                quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes());
            }
            byte => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    quoted
}

const fn needs_quote(byte: u8) -> bool {
    byte < 0x20 || byte == 0x7f || byte == b'"' || byte == b'\\'
}

fn attach(raw: RawFile, patches: &mut Patches, incomplete: &mut bool) -> FileDiff {
    let (sections, complete) = patches.take(&raw);
    let section_incomplete = sections.iter().any(|section| section.incomplete);
    if !complete || section_incomplete {
        *incomplete = true;
    }
    let binary = sections.iter().any(|section| section.binary);
    let hunks = sections
        .into_iter()
        .flat_map(|section| section.hunks)
        .collect::<Vec<_>>();
    let content = if is_commit(raw.old_mode) || is_commit(raw.new_mode) {
        DiffContent::Submodule
    } else if binary {
        DiffContent::Binary
    } else if hunks.is_empty() && (!complete || section_incomplete) {
        DiffContent::Unavailable
    } else {
        DiffContent::Text(hunks)
    };
    let stats = match &content {
        DiffContent::Text(hunks) => Some(line_stats(hunks)),
        DiffContent::Binary | DiffContent::Submodule | DiffContent::Unavailable => None,
    };
    FileDiff {
        file: ChangedFile {
            old_path: raw.old_path,
            new_path: raw.new_path,
            kind: raw.kind,
            incomplete: !complete || section_incomplete,
            stats,
        },
        old_mode: raw.old_mode,
        new_mode: raw.new_mode,
        content,
    }
}

const fn is_commit(mode: Option<u16>) -> bool {
    matches!(mode, Some(mode) if mode & 0o170_000 == 0o160_000)
}

fn line_stats(hunks: &[Hunk]) -> LineStats {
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

fn mode(bytes: &[u8]) -> Result<Option<u16>, Error> {
    if bytes == b"000000" {
        return Ok(None);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(Error::Invalid("git file mode"));
    };
    let Ok(mode) = u16::from_str_radix(text, 8) else {
        return Err(Error::Invalid("git file mode"));
    };
    Ok(Some(mode))
}

#[derive(Debug)]
struct Budget {
    remaining: usize,
}

impl Budget {
    const fn new(remaining: usize) -> Self {
        Self { remaining }
    }

    const fn charge(&mut self, cost: usize) -> bool {
        if cost > self.remaining {
            return false;
        }
        self.remaining -= cost;
        true
    }

    fn take_hunks(&mut self, hunks: &mut Vec<Hunk>) -> bool {
        let mut used = 0;
        for (index, hunk) in hunks.iter().enumerate() {
            let cost = hunk_cost(hunk);
            if cost > self.remaining - used {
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

fn path_cost(path: &Path) -> usize {
    2 + escaped_len(&path.to_string_lossy())
}

fn paths_cost(old: Option<&Path>, new: Option<&Path>) -> usize {
    old.into_iter().chain(new).map(path_cost).sum::<usize>()
}

fn changed_cost(file: &ChangedFile) -> usize {
    CHANGE_COST + paths_cost(file.old_path.as_deref(), file.new_path.as_deref())
}

fn diff_cost(file: &FileDiff) -> usize {
    FILE_COST + paths_cost(file.file.old_path.as_deref(), file.file.new_path.as_deref())
}

fn push_changed(file: ChangedFile, budget: &mut Budget, out: &mut Vec<ChangedFile>) -> bool {
    if !budget.charge(changed_cost(&file)) {
        return false;
    }
    out.push(file);
    true
}

fn push_diff(
    file: FileDiff,
    budget: &mut Budget,
    out: &mut Vec<FileDiff>,
    truncated: &mut bool,
) -> bool {
    if !budget.charge(diff_cost(&file)) {
        *truncated = true;
        return false;
    }
    finish_diff(file, budget, out, truncated);
    true
}

fn finish_diff(
    mut file: FileDiff,
    budget: &mut Budget,
    out: &mut Vec<FileDiff>,
    truncated: &mut bool,
) {
    if let DiffContent::Text(hunks) = &mut file.content {
        if !budget.take_hunks(hunks) {
            file.file.incomplete = true;
            *truncated = true;
        }
        file.file.stats = Some(line_stats(hunks));
    }
    out.push(file);
}

async fn push_untracked_change(
    root: &Path,
    entry: UntrackedEntry,
    budget: &mut Budget,
    out: &mut Vec<ChangedFile>,
    incomplete: &mut bool,
) -> Result<bool, Error> {
    let mut file = ChangedFile {
        old_path: None,
        new_path: Some(entry.path.clone()),
        kind: FileKind::Untracked,
        incomplete: false,
        stats: None,
    };
    if !budget.charge(changed_cost(&file)) {
        *incomplete = true;
        return Ok(false);
    }
    let read = read_untracked(root, &entry.path, budget.remaining).await?;
    let (file_incomplete, stats, bytes) = match read {
        UntrackedRead::Complete { stats, bytes, .. } => (false, stats, bytes),
        UntrackedRead::Unavailable => (false, None, 0),
        UntrackedRead::Cutoff { bytes, .. } => (true, None, bytes),
    };
    *incomplete |= file_incomplete;
    budget.remaining -= bytes;
    file.incomplete = file_incomplete;
    file.stats = stats;
    out.push(file);
    Ok(true)
}

async fn push_untracked_diff(
    root: &Path,
    entry: UntrackedEntry,
    budget: &mut Budget,
    out: &mut Vec<FileDiff>,
    truncated: &mut bool,
) -> Result<bool, Error> {
    let mut file = FileDiff {
        file: ChangedFile {
            old_path: None,
            new_path: Some(entry.path.clone()),
            kind: FileKind::Untracked,
            incomplete: false,
            stats: None,
        },
        old_mode: None,
        new_mode: None,
        content: DiffContent::Unavailable,
    };
    if !budget.charge(diff_cost(&file)) {
        *truncated = true;
        return Ok(false);
    }
    if !entry.directory {
        let read = read_untracked(root, &entry.path, budget.remaining).await?;
        let (file_incomplete, new_mode, stats, content) = match read {
            UntrackedRead::Complete {
                mode,
                content,
                stats,
                ..
            } => (false, Some(mode), stats, content),
            UntrackedRead::Unavailable => (false, None, None, DiffContent::Unavailable),
            UntrackedRead::Cutoff { content, .. } => (true, None, None, content),
        };
        *truncated |= file_incomplete;
        file.new_mode = new_mode;
        file.file.incomplete = file_incomplete;
        file.file.stats = stats;
        file.content = content;
    }
    finish_diff(file, budget, out, truncated);
    Ok(true)
}

fn sort_changes(files: &mut [ChangedFile]) {
    files.sort_by(|left, right| path(left).cmp(path(right)));
}

fn sort_diffs(files: &mut [FileDiff]) {
    files.sort_by(|left, right| path(&left.file).cmp(path(&right.file)));
}

fn path(file: &ChangedFile) -> &Path {
    file.new_path
        .as_deref()
        .or(file.old_path.as_deref())
        .unwrap_or_else(|| Path::new(""))
}

fn parse_hunk_header(line: &[u8]) -> Option<HunkHeader> {
    let rest = line.strip_prefix(b"@@ -")?;
    let before_end = rest.iter().position(|byte| *byte == b' ')?;
    let (before, rest) = rest.split_at(before_end);
    let after = rest.strip_prefix(b" +")?;
    let after_end = after.windows(3).position(|pair| pair == b" @@")?;
    let (after, _suffix) = after.split_at(after_end);
    let (before_hunk_start, before_hunk_len) = range(before)?;
    let (after_hunk_start, after_hunk_len) = range(after)?;
    Some(HunkHeader {
        before_hunk_start,
        before_hunk_len,
        after_hunk_start,
        after_hunk_len,
    })
}

fn range(bytes: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(bytes).ok()?;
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
            character if character.is_control() => 6,
            _ => character.len_utf8(),
        })
        .sum()
}

#[derive(Debug)]
enum UntrackedRead {
    Complete {
        mode: u16,
        content: DiffContent,
        stats: Option<LineStats>,
        bytes: usize,
    },
    Unavailable,
    Cutoff {
        content: DiffContent,
        bytes: usize,
    },
}

fn symlink_read(target: &Path) -> UntrackedRead {
    UntrackedRead::Complete {
        mode: 0o120_000,
        content: text_hunk(vec![target.to_string_lossy().into_owned()]),
        stats: Some(LineStats {
            added: 1,
            removed: 0,
        }),
        bytes: 0,
    }
}

const fn oversized_read() -> UntrackedRead {
    UntrackedRead::Cutoff {
        content: DiffContent::Unavailable,
        bytes: 0,
    }
}

async fn read_untracked(root: &Path, path: &Path, limit: usize) -> Result<UntrackedRead, Error> {
    use tokio::io::AsyncReadExt as _;
    let absolute = root.join(path);
    let metadata = tokio::fs::symlink_metadata(&absolute).await?;
    if metadata.file_type().is_symlink() {
        return Ok(symlink_read(&tokio::fs::read_link(&absolute).await?));
    }
    if !metadata.is_file() {
        return Ok(UntrackedRead::Unavailable);
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Ok(oversized_read());
    }
    let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    let read = size.min(limit);
    let mut bytes = Vec::new();
    let file = tokio::fs::File::open(&absolute).await?;
    file.take(u64::try_from(read).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .await?;
    let truncated = read < size;
    if truncated {
        bytes = complete_lines(&bytes);
    }
    if bytes.contains(&0) {
        return Ok(UntrackedRead::Complete {
            mode: 0o100_644,
            content: DiffContent::Binary,
            stats: None,
            bytes: read,
        });
    }
    let lines = lines(&bytes);
    let stats = (!truncated).then_some(LineStats {
        added: lines.len(),
        removed: 0,
    });
    let content = text_hunk(lines);
    Ok(if truncated {
        UntrackedRead::Cutoff {
            content,
            bytes: read,
        }
    } else {
        UntrackedRead::Complete {
            mode: 0o100_644,
            content,
            stats,
            bytes: read,
        }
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use proptest::prelude::*;

    use super::parse_tracked;

    const SAMPLE_TRACKED: &[u8] = concat!(
        ":100644 100644 1111111 2222222 M\0src/lib.rs\0",
        ":100644 100644 3333333 4444444 R100\0old/name.rs\0new/name.rs\0",
        "\0",
        "diff --git a/src/lib.rs b/src/lib.rs\n",
        "--- a/src/lib.rs\n",
        "+++ b/src/lib.rs\n",
        "@@ -1,2 +1,2 @@ fn non_utf8_\x7f()\n",
        "-old\n",
        "+new\n",
        " context\n",
        "diff --git a/old/name.rs b/new/name.rs\n",
        "similarity index 100%\n",
        "rename from old/name.rs\n",
        "rename to new/name.rs\n",
    )
    .as_bytes();

    proptest! {
        #[test]
        fn truncated_tracked_prefixes_never_panic_or_emit_empty_paths(
            cutoff in 0usize..=SAMPLE_TRACKED.len(),
        ) {
            let prefix = &SAMPLE_TRACKED[..cutoff];
            let truncated = cutoff < SAMPLE_TRACKED.len();
            let conflicts = HashSet::new();
            let (files, patches) = parse_tracked(prefix, truncated, &conflicts)
                .expect("truncated prefix must parse without failing");
            for file in &files {
                prop_assert!(file.old_path.is_some() || file.new_path.is_some());
                for path in [file.old_path.as_ref(), file.new_path.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    prop_assert!(!path.as_os_str().is_empty());
                }
            }
            if truncated {
                prop_assert!(patches.truncated);
            }
        }

        #[test]
        fn arbitrary_bytes_never_panic_parse_tracked(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
            let conflicts = HashSet::new();
            if let Ok((files, _)) = parse_tracked(&bytes, true, &conflicts) {
                for file in &files {
                    prop_assert!(file.old_path.is_some() || file.new_path.is_some());
                    for path in [file.old_path.as_ref(), file.new_path.as_ref()]
                        .into_iter()
                        .flatten()
                    {
                        prop_assert!(!path.as_os_str().is_empty());
                    }
                }
            }
        }
    }
}
