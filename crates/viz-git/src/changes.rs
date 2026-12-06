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
        "--untracked-files=normal",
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
    patch_limit: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<RawFile>, Patches), Error> {
    let raw = raw_files(repo, stage, conflicts, cancel).await?;
    let patches = patch_files(repo, stage, patch_limit, cancel).await?;
    Ok((raw, patches))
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

async fn raw_files(
    repo: &Repository,
    stage: Stage,
    conflicts: &HashSet<PathBuf>,
    cancel: &CancellationToken,
) -> Result<Vec<RawFile>, Error> {
    let mut git = diff_command(repo, stage);
    git.args(["--raw", "-z"]);
    parse_raw(&run(git, cancel).await?, conflicts)
}

fn parse_raw(output: &[u8], conflicts: &HashSet<PathBuf>) -> Result<Vec<RawFile>, Error> {
    let mut fields = output.split(|byte| *byte == 0);
    let mut files = Vec::new();
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        let meta = raw_meta(meta)?;
        let first = fields
            .next()
            .ok_or(Error::Invalid("git diff --raw output"))?;
        let Some(RawPaths {
            old: old_path,
            new: new_path,
        }) = raw_paths(meta.letter, first, &mut fields)?
        else {
            continue;
        };
        if old_path
            .as_ref()
            .is_some_and(|path| conflicts.contains(path))
            || new_path
                .as_ref()
                .is_some_and(|path| conflicts.contains(path))
        {
            continue;
        }
        let kind = match meta.letter {
            b'A' => FileKind::Added,
            b'D' => FileKind::Deleted,
            b'M' => FileKind::Modified,
            b'R' => FileKind::Renamed,
            b'C' => FileKind::Copied,
            b'T' => FileKind::TypeChanged,
            _ => FileKind::Other,
        };
        files.push(RawFile {
            old_path,
            new_path,
            old_mode: mode(meta.old_mode)?,
            new_mode: mode(meta.new_mode)?,
            kind,
            sections: usize::from(meta.letter == b'T') + 1,
        });
    }
    Ok(files)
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
    fn take(&mut self, count: usize) -> (Vec<InProgressPatch>, bool) {
        let mut taken = Vec::with_capacity(count);
        for _ in 0..count {
            let Some(patch) = self.sections.pop_front() else {
                break;
            };
            taken.push(patch);
        }
        let complete = taken.len() == count;
        (taken, complete)
    }
}

#[derive(Debug, Default)]
struct InProgressPatch {
    hunks: Vec<Hunk>,
    hunk: Option<Hunk>,
    binary: bool,
}

impl InProgressPatch {
    fn line(&mut self, line: &[u8]) {
        if line.starts_with(b"@@") {
            self.finish_hunk();
            if let Some(header) = parse_hunk_header(line) {
                self.hunk = Some(Hunk {
                    header,
                    lines: Vec::new(),
                });
            }
            return;
        }
        if line.starts_with(b"\\") {
            return;
        }
        let Some(hunk) = &mut self.hunk else {
            self.binary |= line.starts_with(b"Binary files ");
            return;
        };
        let Some(prefix) = line.first() else {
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
    }

    fn finish_hunk(&mut self) {
        if let Some(hunk) = self.hunk.take() {
            self.hunks.push(hunk);
        }
    }

    fn finish(&mut self) {
        self.finish_hunk();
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
            self.finish();
            self.current = Some(InProgressPatch::default());
            return;
        }
        if line.starts_with(b"diff --cc ") || line.starts_with(b"diff --combined ") {
            self.finish();
            self.current = None;
            return;
        }
        if let Some(patch) = &mut self.current {
            patch.line(line);
        }
    }

    fn finish(&mut self) {
        if let Some(mut patch) = self.current.take() {
            patch.finish();
            self.sections.push(patch);
        }
    }
}

fn parse_patch(output: &[u8], truncated: bool) -> Vec<InProgressPatch> {
    let mut parser = PatchParser::default();
    for line in output.split_inclusive(|byte| *byte == b'\n') {
        if truncated && !line.ends_with(b"\n") {
            break;
        }
        parser.line(line);
    }
    parser.finish();
    parser.sections
}

async fn patch_files(
    repo: &Repository,
    stage: Stage,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Patches, Error> {
    let mut git = diff_command(repo, stage);
    git.args([
        "--patch",
        "--submodule=short",
        "-U3",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    let (output, truncated) = run_limited(git, limit, cancel).await?;
    let mut sections = parse_patch(&output, truncated);
    if truncated {
        sections.pop();
    }
    Ok(Patches {
        sections: sections.into(),
        truncated,
    })
}

fn attach(raw: RawFile, patches: &mut Patches, incomplete: &mut bool) -> FileDiff {
    let (sections, complete) = patches.take(raw.sections);
    if !complete {
        *incomplete = true;
    }
    let mut binary = false;
    let mut hunks = Vec::new();
    for section in sections {
        binary |= section.binary;
        hunks.extend(section.hunks);
    }
    let content = if is_commit(raw.old_mode) || is_commit(raw.new_mode) {
        DiffContent::Submodule
    } else if binary {
        DiffContent::Binary
    } else if complete {
        DiffContent::Text(hunks)
    } else {
        DiffContent::Unavailable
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
            incomplete: !complete,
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

fn changed_cost(file: &ChangedFile) -> usize {
    CHANGE_COST
        + file
            .old_path
            .iter()
            .chain(file.new_path.iter())
            .map(|path| path_cost(path))
            .sum::<usize>()
}

fn diff_cost(file: &FileDiff) -> usize {
    FILE_COST
        + file
            .file
            .old_path
            .iter()
            .chain(file.file.new_path.iter())
            .map(|path| path_cost(path))
            .sum::<usize>()
}

fn push_changed(file: ChangedFile, budget: &mut Budget, out: &mut Vec<ChangedFile>) -> bool {
    if !budget.charge(changed_cost(&file)) {
        return false;
    }
    out.push(file);
    true
}

fn push_diff(
    mut file: FileDiff,
    budget: &mut Budget,
    out: &mut Vec<FileDiff>,
    truncated: &mut bool,
) -> bool {
    if !budget.charge(diff_cost(&file)) {
        *truncated = true;
        return false;
    }
    let mut fits = !file.file.incomplete;
    if let DiffContent::Text(hunks) = &mut file.content {
        if !budget.take_hunks(hunks) {
            file.file.incomplete = true;
            *truncated = true;
            fits = false;
        }
        file.file.stats = Some(line_stats(hunks));
    }
    out.push(file);
    fits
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
    let cost = changed_cost(&file);
    if cost > budget.remaining {
        *incomplete = true;
        return Ok(false);
    }
    if entry.directory {
        if !budget.charge(cost) {
            *incomplete = true;
            return Ok(false);
        }
        out.push(file);
        return Ok(true);
    }
    let read = read_untracked(root, &entry.path, budget.remaining - cost).await?;
    budget.remaining -= read.bytes;
    let incomplete_file = read.limited || read.truncated;
    *incomplete |= incomplete_file;
    file.incomplete = incomplete_file;
    file.stats = if incomplete_file { None } else { read.stats };
    if !budget.charge(cost) {
        *incomplete = true;
        return Ok(false);
    }
    out.push(file);
    Ok(!read.truncated)
}

async fn push_untracked_diff(
    root: &Path,
    entry: UntrackedEntry,
    budget: &mut Budget,
    out: &mut Vec<FileDiff>,
    truncated: &mut bool,
) -> Result<bool, Error> {
    let placeholder = FileDiff {
        file: ChangedFile {
            old_path: None,
            new_path: Some(entry.path.clone()),
            kind: FileKind::Untracked,
            incomplete: false,
            stats: None,
        },
        old_mode: None,
        new_mode: Some(0o100_644),
        content: DiffContent::Unavailable,
    };
    let cost = diff_cost(&placeholder);
    if cost > budget.remaining {
        *truncated = true;
        return Ok(false);
    }
    let mut file = placeholder;
    if !entry.directory {
        let read = read_untracked(root, &entry.path, budget.remaining - cost).await?;
        *truncated |= read.truncated;
        file.new_mode = (read.mode != 0).then_some(read.mode);
        file.file.incomplete = read.truncated;
        file.file.stats = read.stats;
        file.content = read.content;
    }
    Ok(push_diff(file, budget, out, truncated))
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
            character if character.is_control() => 6,
            _ => character.len_utf8(),
        })
        .sum()
}

#[derive(Debug)]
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

    const fn unavailable() -> Self {
        Self {
            mode: 0,
            content: DiffContent::Unavailable,
            stats: None,
            limited: false,
            truncated: false,
            bytes: 0,
        }
    }
}

async fn read_untracked(root: &Path, path: &Path, limit: usize) -> Result<Untracked, Error> {
    use tokio::io::AsyncReadExt as _;
    let absolute = root.join(path);
    let metadata = tokio::fs::symlink_metadata(&absolute).await?;
    if metadata.is_dir() {
        return Ok(Untracked::unavailable());
    }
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
    file.take(u64::try_from(read).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .await?;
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
