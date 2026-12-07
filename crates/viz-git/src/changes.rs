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
        let status = self.read_status(cancel).await?;
        let conflicts = status.conflict_paths();
        let (staged_raw, mut staged_patches) = self
            .tracked(Stage::Index, &conflicts, MAX_SUMMARY_BYTES, cancel)
            .await?;
        let (unstaged_raw, mut unstaged_patches) = self
            .tracked(Stage::Worktree, &conflicts, MAX_SUMMARY_BYTES, cancel)
            .await?;
        let mut budget = Budget::new(max_bytes);
        let mut limit = FileLimit::new();
        let mut staged = staged_patches.collect_changes(staged_raw, &mut budget, &mut limit);
        let mut unstaged = unstaged_patches.collect_changes(unstaged_raw, &mut budget, &mut limit);
        status
            .collect_changes(
                self.checkout_path()?,
                &mut budget,
                &mut limit,
                &mut unstaged,
            )
            .await?;
        let incomplete = staged_patches.truncated || unstaged_patches.truncated || limit.cut;
        staged.sort_by(|left, right| left.path().cmp(right.path()));
        unstaged.sort_by(|left, right| left.path().cmp(right.path()));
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
        let status = self.read_status(cancel).await?;
        let conflicts = status.conflict_paths();
        let (staged_raw, mut staged_patches) = self
            .tracked(Stage::Index, &conflicts, max_bytes, cancel)
            .await?;
        let (unstaged_raw, mut unstaged_patches) = self
            .tracked(Stage::Worktree, &conflicts, max_bytes, cancel)
            .await?;
        let mut budget = Budget::new(max_bytes);
        let mut limit = FileLimit::new();
        let mut staged = staged_patches.collect_diffs(staged_raw, &mut budget, &mut limit);
        let mut unstaged = unstaged_patches.collect_diffs(unstaged_raw, &mut budget, &mut limit);
        status
            .collect_diffs(
                self.checkout_path()?,
                &mut budget,
                &mut limit,
                &mut unstaged,
            )
            .await?;
        let truncated = staged_patches.truncated || unstaged_patches.truncated || limit.cut;
        staged.sort_by(|left, right| left.file.path().cmp(right.file.path()));
        unstaged.sort_by(|left, right| left.file.path().cmp(right.file.path()));
        Ok(Diff {
            staged,
            unstaged,
            truncated,
        })
    }
}

impl Patches {
    fn collect_changes(
        &mut self,
        raw: Vec<RawFile>,
        budget: &mut Budget,
        limit: &mut FileLimit,
    ) -> Vec<ChangedFile> {
        let mut out = Vec::new();
        for file in raw {
            if !limit.take() {
                break;
            }
            let file = self.attach(file, &mut limit.cut).file;
            if !budget.push_changed(file, &mut out) {
                limit.cut = true;
                break;
            }
        }
        out
    }

    fn collect_diffs(
        &mut self,
        raw: Vec<RawFile>,
        budget: &mut Budget,
        limit: &mut FileLimit,
    ) -> Vec<FileDiff> {
        let mut out = Vec::new();
        for raw in raw {
            if !limit.take() {
                break;
            }
            let entry = self.attach(raw, &mut limit.cut);
            if !budget.push_diff(entry, &mut out, &mut limit.cut) {
                break;
            }
        }
        out
    }
}

impl Status {
    fn conflict_paths(&self) -> HashSet<PathBuf> {
        self.conflicts
            .iter()
            .map(|conflict| conflict.path.clone())
            .collect()
    }

    async fn collect_changes(
        self,
        root: &Path,
        budget: &mut Budget,
        limit: &mut FileLimit,
        out: &mut Vec<ChangedFile>,
    ) -> Result<(), Error> {
        for conflict in self.conflicts {
            if !limit.take() {
                break;
            }
            if !budget.push_changed(conflict.into_changed(), out) {
                limit.cut = true;
                break;
            }
        }
        for entry in self.untracked {
            if !limit.take() {
                break;
            }
            if !budget
                .push_untracked_change(root, entry, out, &mut limit.cut)
                .await?
            {
                break;
            }
        }
        Ok(())
    }

    async fn collect_diffs(
        self,
        root: &Path,
        budget: &mut Budget,
        limit: &mut FileLimit,
        out: &mut Vec<FileDiff>,
    ) -> Result<(), Error> {
        for conflict in self.conflicts {
            if !limit.take() {
                break;
            }
            if !budget.push_diff(conflict.into_diff(), out, &mut limit.cut) {
                break;
            }
        }
        for entry in self.untracked {
            if !limit.take() {
                break;
            }
            if !budget
                .push_untracked_diff(root, entry, out, &mut limit.cut)
                .await?
            {
                break;
            }
        }
        Ok(())
    }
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

impl Repository {
    async fn read_status(&self, cancel: &CancellationToken) -> Result<Status, Error> {
        let mut git = command(self.open_path());
        git.args([
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]);
        let output = run(git, cancel).await?;
        Status::parse(&output)
    }
}

impl Status {
    fn parse(output: &[u8]) -> Result<Self, Error> {
        let mut status = Self::default();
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

impl Repository {
    async fn tracked(
        &self,
        stage: Stage,
        conflicts: &HashSet<PathBuf>,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<(Vec<RawFile>, Patches), Error> {
        let mut git = self.diff_command(stage);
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

    fn diff_command(&self, stage: Stage) -> Command {
        let mut git = command(self.open_path());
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
                // An unstaged rename is a deletion plus an untracked file, just
                // as `git status` reports it.
                git.args(["diff", "--no-renames"]);
            }
        }
        git.args(["--no-ext-diff", "--no-textconv", "--no-relative"]);
        git
    }
}

fn parse_tracked(
    output: &[u8],
    truncated: bool,
    conflicts: &HashSet<PathBuf>,
) -> Result<(Vec<RawFile>, Patches), Error> {
    let (raw_output, patch_output) = split_tracked(output);
    let (files, raw_incomplete) = RawFile::parse_all(raw_output, conflicts, truncated)?;
    let mut patches = Patches::parse(patch_output, truncated);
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

impl RawFile {
    fn parse_all(
        output: &[u8],
        conflicts: &HashSet<PathBuf>,
        output_truncated: bool,
    ) -> Result<(Vec<Self>, bool), Error> {
        let mut fields = RawFields::new(output);
        let mut files = Vec::new();
        let mut incomplete = false;
        while let Some(meta) = fields.next() {
            let Ok(meta) = RawMeta::parse(meta) else {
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
            let paths = match RawPaths::parse(meta.letter, first, &mut fields) {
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
            files.push(Self::parse(&meta, paths)?);
        }
        if !fields.is_empty() {
            if !output_truncated {
                return Err(Error::Invalid("git diff --raw output"));
            }
            incomplete = true;
        }
        Ok((files, incomplete))
    }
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

impl RawFile {
    fn parse(meta: &RawMeta<'_>, paths: RawPaths) -> Result<Self, Error> {
        let kind = match meta.letter {
            b'A' => FileKind::Added,
            b'D' => FileKind::Deleted,
            b'M' => FileKind::Modified,
            b'R' => FileKind::Renamed,
            b'C' => FileKind::Copied,
            b'T' => FileKind::TypeChanged,
            _ => FileKind::Other,
        };
        Ok(Self {
            old_path: paths.old,
            new_path: paths.new,
            old_mode: mode(meta.old_mode)?,
            new_mode: mode(meta.new_mode)?,
            kind,
            sections: usize::from(meta.letter == b'T') + 1,
        })
    }
}

struct RawMeta<'a> {
    old_mode: &'a [u8],
    new_mode: &'a [u8],
    letter: u8,
}

impl<'a> RawMeta<'a> {
    fn parse(meta: &'a [u8]) -> Result<Self, Error> {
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
        Ok(Self {
            old_mode,
            new_mode,
            letter,
        })
    }
}

struct RawPaths {
    old: Option<PathBuf>,
    new: Option<PathBuf>,
}

impl RawPaths {
    fn parse<'a>(
        letter: u8,
        first: &'a [u8],
        fields: &mut impl Iterator<Item = &'a [u8]>,
    ) -> Result<Option<Self>, Error> {
        Ok(match letter {
            b'A' => Some(Self {
                old: None,
                new: Some(bytes_path(first)),
            }),
            b'D' => Some(Self {
                old: Some(bytes_path(first)),
                new: None,
            }),
            b'R' | b'C' => {
                let second = fields
                    .next()
                    .filter(|path| !path.is_empty())
                    .ok_or(Error::Invalid("git diff --raw output"))?;
                Some(Self {
                    old: Some(bytes_path(first)),
                    new: Some(bytes_path(second)),
                })
            }
            b'U' => None,
            _ => {
                let path = bytes_path(first);
                Some(Self {
                    old: Some(path.clone()),
                    new: Some(path),
                })
            }
        })
    }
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
            if !raw.patch_header_matches(&section.header) {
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
            if let Some(header) = HunkHeader::parse(line) {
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

impl Patches {
    fn parse(output: &[u8], truncated: bool) -> Self {
        let mut parser = PatchParser::default();
        for line in output.split_inclusive(|byte| *byte == b'\n') {
            if truncated && !line.ends_with(b"\n") {
                break;
            }
            parser.line(line);
        }
        parser.finish(truncated);
        Self {
            sections: parser.sections.into(),
            truncated,
        }
    }
}

fn line_without_newline(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

impl RawFile {
    fn display_paths(&self) -> Option<(&Path, &Path)> {
        match (self.old_path.as_deref(), self.new_path.as_deref()) {
            (Some(old), Some(new)) => Some((old, new)),
            (Some(old), None) => Some((old, old)),
            (None, Some(new)) => Some((new, new)),
            (None, None) => None,
        }
    }

    fn patch_header_matches(&self, header: &[u8]) -> bool {
        let Some((old, new)) = self.display_paths() else {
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

impl Patches {
    fn attach(&mut self, raw: RawFile, incomplete: &mut bool) -> FileDiff {
        let (sections, complete) = self.take(&raw);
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
            DiffContent::Text(hunks) => Some(LineStats::from_hunks(hunks)),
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
}

const fn is_commit(mode: Option<u16>) -> bool {
    matches!(mode, Some(mode) if mode & 0o170_000 == 0o160_000)
}

impl LineStats {
    fn from_hunks(hunks: &[Hunk]) -> Self {
        let mut stats = Self::default();
        for line in hunks.iter().flat_map(|hunk| &hunk.lines) {
            match line.0 {
                DiffLineKind::Add => stats.added += 1,
                DiffLineKind::Remove => stats.removed += 1,
                DiffLineKind::Context => {}
            }
        }
        stats
    }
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
            let cost = hunk.cost();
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

    fn push_changed(&mut self, file: ChangedFile, out: &mut Vec<ChangedFile>) -> bool {
        if !self.charge(file.cost()) {
            return false;
        }
        out.push(file);
        true
    }

    fn push_diff(&mut self, file: FileDiff, out: &mut Vec<FileDiff>, truncated: &mut bool) -> bool {
        if !self.charge(file.cost()) {
            *truncated = true;
            return false;
        }
        self.finish_diff(file, out, truncated);
        true
    }

    fn finish_diff(&mut self, mut file: FileDiff, out: &mut Vec<FileDiff>, truncated: &mut bool) {
        if let DiffContent::Text(hunks) = &mut file.content {
            if !self.take_hunks(hunks) {
                file.file.incomplete = true;
                *truncated = true;
            }
            file.file.stats = Some(LineStats::from_hunks(hunks));
        }
        out.push(file);
    }

    async fn push_untracked_change(
        &mut self,
        root: &Path,
        entry: UntrackedEntry,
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
        if !self.charge(file.cost()) {
            *incomplete = true;
            return Ok(false);
        }
        let read = UntrackedRead::read(root, &entry.path, self.remaining).await?;
        let (file_incomplete, stats, bytes) = match read {
            UntrackedRead::Complete { stats, bytes, .. } => (false, stats, bytes),
            UntrackedRead::Unavailable => (false, None, 0),
            UntrackedRead::Cutoff { bytes, .. } => (true, None, bytes),
        };
        *incomplete |= file_incomplete;
        self.remaining -= bytes;
        file.incomplete = file_incomplete;
        file.stats = stats;
        out.push(file);
        Ok(true)
    }

    async fn push_untracked_diff(
        &mut self,
        root: &Path,
        entry: UntrackedEntry,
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
        if !self.charge(file.cost()) {
            *truncated = true;
            return Ok(false);
        }
        if !entry.directory {
            let read = UntrackedRead::read(root, &entry.path, self.remaining).await?;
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
        self.finish_diff(file, out, truncated);
        Ok(true)
    }
}

fn path_cost(path: &Path) -> usize {
    2 + escaped_len(&path.to_string_lossy())
}

fn paths_cost(old: Option<&Path>, new: Option<&Path>) -> usize {
    old.into_iter().chain(new).map(path_cost).sum::<usize>()
}

impl ChangedFile {
    fn cost(&self) -> usize {
        CHANGE_COST + paths_cost(self.old_path.as_deref(), self.new_path.as_deref())
    }
}

impl FileDiff {
    fn cost(&self) -> usize {
        FILE_COST + paths_cost(self.file.old_path.as_deref(), self.file.new_path.as_deref())
    }
}

impl ChangedFile {
    fn path(&self) -> &Path {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or_else(|| Path::new(""))
    }
}

impl HunkHeader {
    fn parse(line: &[u8]) -> Option<Self> {
        let rest = line.strip_prefix(b"@@ -")?;
        let before_end = rest.iter().position(|byte| *byte == b' ')?;
        let (before, rest) = rest.split_at(before_end);
        let after = rest.strip_prefix(b" +")?;
        let after_end = after.windows(3).position(|pair| pair == b" @@")?;
        let (after, _suffix) = after.split_at(after_end);
        let (before_hunk_start, before_hunk_len) = range(before)?;
        let (after_hunk_start, after_hunk_len) = range(after)?;
        Some(Self {
            before_hunk_start,
            before_hunk_len,
            after_hunk_start,
            after_hunk_len,
        })
    }
}

fn range(bytes: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (start, len) = text.split_once(',').unwrap_or((text, "1"));
    Some((start.parse().ok()?, len.parse().ok()?))
}

impl Hunk {
    fn cost(&self) -> usize {
        HUNK_COST
            + self
                .lines
                .iter()
                .map(|(_, text)| LINE_COST + escaped_len(text))
                .sum::<usize>()
    }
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

impl UntrackedRead {
    fn symlink(target: &Path) -> Self {
        Self::Complete {
            mode: 0o120_000,
            content: DiffContent::text(vec![target.to_string_lossy().into_owned()]),
            stats: Some(LineStats {
                added: 1,
                removed: 0,
            }),
            bytes: 0,
        }
    }

    const fn oversized() -> Self {
        Self::Cutoff {
            content: DiffContent::Unavailable,
            bytes: 0,
        }
    }

    async fn read(root: &Path, path: &Path, limit: usize) -> Result<Self, Error> {
        use tokio::io::AsyncReadExt as _;
        let absolute = root.join(path);
        let metadata = tokio::fs::symlink_metadata(&absolute).await?;
        if metadata.file_type().is_symlink() {
            return Ok(Self::symlink(&tokio::fs::read_link(&absolute).await?));
        }
        if !metadata.is_file() {
            return Ok(Self::Unavailable);
        }
        if metadata.len() > MAX_FILE_BYTES {
            return Ok(Self::oversized());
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
            return Ok(Self::Complete {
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
        let content = DiffContent::text(lines);
        Ok(if truncated {
            Self::Cutoff {
                content,
                bytes: read,
            }
        } else {
            Self::Complete {
                mode: 0o100_644,
                content,
                stats,
                bytes: read,
            }
        })
    }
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

impl DiffContent {
    fn text(lines: Vec<String>) -> Self {
        if lines.is_empty() {
            return Self::Text(Vec::new());
        }
        let after_hunk_len = u32::try_from(lines.len()).unwrap_or(u32::MAX);
        Self::Text(vec![Hunk {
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
