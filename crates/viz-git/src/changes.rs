//! Bounded working-tree change summaries and patches, including staged and
//! untracked files.

use std::{
    collections::HashSet,
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
    diff::{
        Rewrites,
        blob::{
            self, Platform, ResourceKind, UnifiedDiff,
            pipeline::{Mode, WorktreeRoots},
            platform::prepare_diff::Operation,
            unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader},
        },
        index::ChangeRef,
    },
    objs::tree::EntryKind,
    status::{
        Item, UntrackedFiles, index_worktree,
        plumbing::index_as_worktree::{Change, EntryStatus},
        tree_index::TrackRenames,
    },
};
use tokio_util::sync::CancellationToken;

use crate::{Cancel, Error, Repository, path_bytes};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SUMMARY_BYTES: u64 = 16 * MAX_FILE_BYTES;
const MAX_FILES: usize = 1_000;
const MAX_PATH_BYTES: usize = 128 * 1024;
const MAX_RENAME_CANDIDATES: usize = 200;
/// Unchanged lines shown around each change in a patch, as Git does.
const PATCH_CONTEXT: u32 = 3;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub staged: Vec<ChangedFile>,
    pub unstaged: Vec<ChangedFile>,
    pub stats: LineStats,
    pub incomplete: bool,
}

/// Unified patches of the staged and unstaged changes, cut off at a byte
/// budget shared between them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Patches {
    pub staged: String,
    pub unstaged: String,
    /// Some of the patch text is missing: the budget ran out.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub old_path: Option<PathBuf>,
    pub new_path: Option<PathBuf>,
    pub kind: FileKind,
    pub incomplete: bool,
    pub stats: Option<LineStats>,
}

impl Repository {
    /// Returns the current branch, if HEAD is attached.
    ///
    /// # Errors
    /// Returns an error if the repository or HEAD cannot be read.
    pub async fn branch(&self, cancel: &CancellationToken) -> Result<Option<String>, Error> {
        self.read(cancel, |repo, _| {
            Ok(repo.head_name()?.and_then(|name| {
                name.as_bstr()
                    .strip_prefix(b"refs/heads/")
                    .map(|branch| branch.to_str_lossy().into_owned())
            }))
        })
        .await
    }

    /// Summarizes staged (HEAD vs index) and unstaged (index vs working tree,
    /// including untracked files) changes separately within bounded budgets.
    ///
    /// # Errors
    /// Returns an error when the repository cannot be read.
    pub async fn changes(&self, cancel: &CancellationToken) -> Result<Changes, Error> {
        self.read(cancel, |repo, cancel| {
            let deltas = Deltas::read(repo, cancel)?;
            let mut caches = Caches::new(repo)?;
            let mut budget = SummaryBudget::new();
            let staged = budget.summarize(repo, &mut caches.staged, &deltas.staged, cancel)?;
            let unstaged =
                budget.summarize(repo, &mut caches.unstaged, &deltas.unstaged, cancel)?;
            Ok(Changes {
                staged,
                unstaged,
                stats: budget.stats,
                incomplete: budget.incomplete,
            })
        })
        .await
    }

    /// Renders staged (HEAD vs index) and unstaged (index vs working tree,
    /// including untracked files) changes as unified patches of at most
    /// `max_bytes` together. Files over the per-file size limit show as
    /// binary.
    ///
    /// # Errors
    /// Returns an error when the repository cannot be read.
    pub async fn patches(
        &self,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Patches, Error> {
        self.read(cancel, move |repo, cancel| {
            let deltas = Deltas::read(repo, cancel)?;
            let mut caches = Caches::new(repo)?;
            let mut budget = max_bytes;
            let mut staged = String::new();
            let mut unstaged = String::new();
            let complete = write_patches(
                repo,
                &deltas.staged,
                &mut caches.staged,
                &mut PatchWriter {
                    out: &mut staged,
                    budget: &mut budget,
                },
                cancel,
            )? && write_patches(
                repo,
                &deltas.unstaged,
                &mut caches.unstaged,
                &mut PatchWriter {
                    out: &mut unstaged,
                    budget: &mut budget,
                },
                cancel,
            )?;
            Ok(Patches {
                staged,
                unstaged,
                truncated: !complete,
            })
        })
        .await
    }
}

/// Writes `deltas` as patches; returns `false` once `out` runs out of room.
fn write_patches(
    repo: &gix::Repository,
    deltas: &[Delta],
    cache: &mut Platform,
    out: &mut PatchWriter<'_>,
    cancel: &Cancel,
) -> Result<bool, Error> {
    for delta in deltas {
        cancel.check()?;
        if !delta.patch(repo, cache, out)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Where one side of a change is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Object(ObjectId),
    Worktree,
}

/// One side of a change.
#[derive(Debug, Clone)]
struct Side {
    path: BString,
    mode: EntryKind,
    source: Source,
}

impl Side {
    const fn object(path: BString, mode: EntryKind, id: ObjectId) -> Self {
        Self {
            path,
            mode,
            source: Source::Object(id),
        }
    }

    const fn worktree(path: BString, mode: EntryKind) -> Self {
        Self {
            path,
            mode,
            source: Source::Worktree,
        }
    }

    /// Its size in bytes, without reading the content.
    fn size(&self, repo: &gix::Repository) -> Result<u64, Error> {
        if matches!(self.mode, EntryKind::Commit | EntryKind::Tree) {
            return Ok(0);
        }
        match self.source {
            Source::Object(id) => Ok(repo.find_header(id)?.size()),
            Source::Worktree => {
                let root = repo.workdir().ok_or(Error::Bare)?;
                let path = root.join(path_bytes(&self.path));
                Ok(std::fs::symlink_metadata(path).map_or(0, |meta| meta.len()))
            }
        }
    }
}

/// A changed file and how to read each side of it.
#[derive(Debug, Clone)]
struct Delta {
    kind: FileKind,
    old: Option<Side>,
    new: Option<Side>,
}

/// The checkout's changes, each list sorted by path.
struct Deltas {
    staged: Vec<Delta>,
    unstaged: Vec<Delta>,
}

impl Deltas {
    fn read(repo: &gix::Repository, cancel: &Cancel) -> Result<Self, Error> {
        let rewrites = Rewrites {
            limit: MAX_RENAME_CANDIDATES,
            ..Rewrites::default()
        };
        let items = repo
            .status(gix::progress::Discard)?
            .untracked_files(UntrackedFiles::Files)
            .index_worktree_submodules(None)
            .index_worktree_rewrites(rewrites)
            .tree_index_track_renames(TrackRenames::Given(rewrites))
            .should_interrupt_owned(cancel.shared_flag())
            .into_iter(None)?;
        let mut staged = Vec::new();
        let mut unstaged = Vec::new();
        let mut conflicts = HashSet::new();
        for item in items {
            cancel.check()?;
            match item? {
                Item::TreeIndex(change) => staged.push(tree_index(&change)),
                Item::IndexWorktree(item) => {
                    if let Some(delta) = index_worktree(item, &mut conflicts) {
                        unstaged.push(delta);
                    }
                }
            }
        }
        // Unresolved merge conflicts belong with the unstaged changes alone.
        staged.retain(|delta| {
            delta
                .new
                .as_ref()
                .or(delta.old.as_ref())
                .is_none_or(|side| !conflicts.contains(&side.path))
        });
        let path = |delta: &Delta| {
            delta
                .new
                .as_ref()
                .or(delta.old.as_ref())
                .map(|side| side.path.clone())
        };
        staged.sort_by_key(path);
        unstaged.sort_by_key(path);
        Ok(Self { staged, unstaged })
    }
}

fn entry_kind(mode: gix::index::entry::Mode) -> EntryKind {
    mode.to_tree_entry_mode()
        .map_or(EntryKind::Blob, |mode| mode.kind())
}

/// A change between `HEAD` and the index.
fn tree_index(change: &ChangeRef<'_, '_>) -> Delta {
    match change {
        ChangeRef::Addition {
            location,
            entry_mode,
            id,
            ..
        } => Delta {
            kind: FileKind::Added,
            old: None,
            new: Some(Side::object(
                location.as_ref().to_owned(),
                entry_kind(*entry_mode),
                id.clone().into_owned(),
            )),
        },
        ChangeRef::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => Delta {
            kind: FileKind::Deleted,
            old: Some(Side::object(
                location.as_ref().to_owned(),
                entry_kind(*entry_mode),
                id.clone().into_owned(),
            )),
            new: None,
        },
        ChangeRef::Modification {
            location,
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
            ..
        } => {
            let (before, after) = (entry_kind(*previous_entry_mode), entry_kind(*entry_mode));
            Delta {
                kind: if type_changed(before, after) {
                    FileKind::TypeChanged
                } else {
                    FileKind::Modified
                },
                old: Some(Side::object(
                    location.as_ref().to_owned(),
                    before,
                    previous_id.clone().into_owned(),
                )),
                new: Some(Side::object(
                    location.as_ref().to_owned(),
                    after,
                    id.clone().into_owned(),
                )),
            }
        }
        ChangeRef::Rewrite {
            source_location,
            source_entry_mode,
            source_id,
            location,
            entry_mode,
            id,
            copy,
            ..
        } => Delta {
            kind: if *copy {
                FileKind::Copied
            } else {
                FileKind::Renamed
            },
            old: Some(Side::object(
                source_location.as_ref().to_owned(),
                entry_kind(*source_entry_mode),
                source_id.clone().into_owned(),
            )),
            new: Some(Side::object(
                location.as_ref().to_owned(),
                entry_kind(*entry_mode),
                id.clone().into_owned(),
            )),
        },
    }
}

/// Whether a mode change turns the file into another kind of thing, as
/// opposed to toggling its executable bit.
fn type_changed(before: EntryKind, after: EntryKind) -> bool {
    let blob = |kind| matches!(kind, EntryKind::Blob | EntryKind::BlobExecutable);
    before != after && !(blob(before) && blob(after))
}

/// A change between the index and the working tree; `None` for one that only
/// refreshes file metadata. Conflicted paths are reported once and recorded in
/// `conflicts`.
fn index_worktree(item: index_worktree::Item, conflicts: &mut HashSet<BString>) -> Option<Delta> {
    match item {
        index_worktree::Item::Modification {
            entry,
            rela_path,
            status,
            ..
        } => index_worktree_modification(
            entry.id,
            entry_kind(entry.mode),
            rela_path,
            &status,
            conflicts,
        ),
        index_worktree::Item::DirectoryContents { entry, .. } => {
            let file = matches!(
                entry.disk_kind,
                Some(gix::dir::entry::Kind::File | gix::dir::entry::Kind::Symlink)
            );
            (entry.status == gix::dir::entry::Status::Untracked && file).then(|| Delta {
                kind: FileKind::Untracked,
                old: None,
                new: Some(Side::worktree(
                    entry.rela_path,
                    if entry.disk_kind == Some(gix::dir::entry::Kind::Symlink) {
                        EntryKind::Link
                    } else {
                        EntryKind::Blob
                    },
                )),
            })
        }
        index_worktree::Item::Rewrite {
            source,
            dirwalk_entry,
            copy,
            ..
        } => {
            let old = match source {
                index_worktree::RewriteSource::RewriteFromIndex {
                    source_entry,
                    source_rela_path,
                    ..
                } => Side::object(
                    source_rela_path,
                    entry_kind(source_entry.mode),
                    source_entry.id,
                ),
                index_worktree::RewriteSource::CopyFromDirectoryEntry {
                    source_dirwalk_entry,
                    ..
                } => Side::worktree(source_dirwalk_entry.rela_path, EntryKind::Blob),
            };
            Some(Delta {
                kind: if copy {
                    FileKind::Copied
                } else {
                    FileKind::Renamed
                },
                old: Some(old),
                new: Some(Side::worktree(dirwalk_entry.rela_path, EntryKind::Blob)),
            })
        }
    }
}

fn index_worktree_modification<T, U>(
    id: ObjectId,
    mode: EntryKind,
    rela_path: BString,
    status: &EntryStatus<T, U>,
    conflicts: &mut HashSet<BString>,
) -> Option<Delta> {
    let old = Side::object(rela_path.clone(), mode, id);
    let (kind, new) = match status {
        EntryStatus::Conflict { .. } => {
            if !conflicts.insert(rela_path.clone()) {
                return None;
            }
            return Some(Delta {
                kind: FileKind::Conflicted,
                old: None,
                new: Some(Side::worktree(rela_path, mode)),
            });
        }
        EntryStatus::Change(Change::Removed) => (FileKind::Deleted, None),
        EntryStatus::Change(Change::Type { worktree_mode }) => (
            FileKind::TypeChanged,
            Some(Side::worktree(
                rela_path,
                worktree_mode
                    .to_tree_entry_mode()
                    .map_or(EntryKind::Blob, |mode| mode.kind()),
            )),
        ),
        EntryStatus::Change(Change::Modification {
            executable_bit_changed,
            ..
        }) => {
            let new_mode = if *executable_bit_changed {
                match mode {
                    EntryKind::Blob => EntryKind::BlobExecutable,
                    EntryKind::BlobExecutable => EntryKind::Blob,
                    other => other,
                }
            } else {
                mode
            };
            (
                FileKind::Modified,
                Some(Side::worktree(rela_path, new_mode)),
            )
        }
        EntryStatus::Change(Change::SubmoduleModification(_)) => {
            (FileKind::Modified, Some(Side::worktree(rela_path, mode)))
        }
        EntryStatus::IntentToAdd => {
            return Some(Delta {
                kind: FileKind::Added,
                old: None,
                new: Some(Side::worktree(rela_path, mode)),
            });
        }
        EntryStatus::NeedsUpdate(_) => return None,
    };
    Some(Delta {
        kind,
        old: Some(old),
        new,
    })
}

/// Diff caches: staged changes compare objects only, while unstaged ones read
/// their new side from the working tree. A cache with a worktree root reads
/// that side from disk even for an object, so the two can't be shared.
struct Caches {
    staged: Platform,
    unstaged: Platform,
}

impl Caches {
    fn new(repo: &gix::Repository) -> Result<Self, Error> {
        let mode = Mode::ToGitUnlessBinaryToTextIsPresent;
        let mut staged = repo.diff_resource_cache(mode, WorktreeRoots::default())?;
        let mut unstaged = repo.diff_resource_cache(
            mode,
            WorktreeRoots {
                old_root: None,
                new_root: repo.workdir().map(Path::to_owned),
            },
        )?;
        for cache in [&mut staged, &mut unstaged] {
            cache.filter.options.large_file_threshold_bytes = MAX_FILE_BYTES;
        }
        Ok(Self { staged, unstaged })
    }
}

/// What a line diff of a change found.
enum LineDiff {
    Text(LineStats),
    /// Binary or over the size limit.
    Binary,
    /// A submodule commit, or nothing to compare.
    None,
}

impl Delta {
    fn path(&self) -> &BStr {
        self.new
            .as_ref()
            .or(self.old.as_ref())
            .map_or_else(|| BStr::new(""), |side| side.path.as_ref())
    }

    /// Diffs the two sides, writing hunks to `out` if given. Returns `None`
    /// when `out` ran out of room.
    fn diff(
        &self,
        repo: &gix::Repository,
        cache: &mut Platform,
        out: Option<&mut PatchWriter<'_>>,
    ) -> Result<Option<LineDiff>, Error> {
        let submodule = |side: &Option<Side>| {
            side.as_ref()
                .is_some_and(|side| side.mode == EntryKind::Commit)
        };
        if self.kind == FileKind::Conflicted || submodule(&self.old) || submodule(&self.new) {
            return Ok(Some(LineDiff::None));
        }
        let path = self.path().to_owned();
        for (side, kind) in [
            (&self.old, ResourceKind::OldOrSource),
            (&self.new, ResourceKind::NewOrDestination),
        ] {
            let (id, mode, rela_path) = match side {
                Some(Side {
                    path,
                    mode,
                    source: Source::Object(id),
                }) => (Some(*id), *mode, path.as_ref()),
                // A null id with a worktree root reads the file from disk.
                Some(Side {
                    path,
                    mode,
                    source: Source::Worktree,
                }) => (Some(repo.object_hash().null()), *mode, path.as_ref()),
                None => (None, EntryKind::Blob, path.as_ref()),
            };
            cache.set_resource(id, mode, rela_path, kind, &repo.objects)?;
        }
        let result = match cache.prepare_diff()?.operation {
            Operation::InternalDiff { algorithm, change } => {
                let input = change.patch_input();
                let diff = blob::Diff::compute(algorithm, &input);
                let stats = LineStats {
                    added: diff.count_additions() as usize,
                    removed: diff.count_removals() as usize,
                };
                match out {
                    Some(out) => {
                        match UnifiedDiff::new(
                            &diff,
                            &input,
                            out,
                            ContextSize::symmetrical(PATCH_CONTEXT),
                        )
                        .consume()
                        {
                            Ok(()) => Some(LineDiff::Text(stats)),
                            Err(error) if error.kind() == io::ErrorKind::StorageFull => None,
                            Err(error) => return Err(error.into()),
                        }
                    }
                    None => Some(LineDiff::Text(stats)),
                }
            }
            Operation::SourceOrDestinationIsBinary | Operation::ExternalCommand { .. } => {
                Some(LineDiff::Binary)
            }
            Operation::NeitherExists => Some(LineDiff::None),
        };
        cache.clear_resource_cache_keep_allocation();
        Ok(result)
    }

    /// Writes this change as a Git-style patch. Returns `false` when `out`
    /// ran out of room.
    fn patch(
        &self,
        repo: &gix::Repository,
        cache: &mut Platform,
        out: &mut PatchWriter<'_>,
    ) -> Result<bool, Error> {
        let path = self.path();
        let old = self.old.as_ref().map_or(path, |side| side.path.as_ref());
        let new = self.new.as_ref().map_or(path, |side| side.path.as_ref());
        let mut header = format!("diff --git a/{old} b/{new}\n");
        match (&self.old, &self.new) {
            (None, Some(side)) => {
                let _ = writeln!(header, "new file mode {}", octal(side.mode));
            }
            (Some(side), None) => {
                let _ = writeln!(header, "deleted file mode {}", octal(side.mode));
            }
            (Some(before), Some(after)) => {
                if before.mode != after.mode {
                    let _ = writeln!(
                        header,
                        "old mode {}\nnew mode {}",
                        octal(before.mode),
                        octal(after.mode)
                    );
                }
                if before.path != after.path {
                    let verb = if self.kind == FileKind::Copied {
                        "copy"
                    } else {
                        "rename"
                    };
                    let _ = writeln!(header, "{verb} from {old}\n{verb} to {new}");
                }
            }
            (None, None) => {}
        }
        if self.kind == FileKind::Conflicted {
            header += "* Unmerged path\n";
            return Ok(out.push(&header));
        }
        let files = format!(
            "--- {}\n+++ {}\n",
            self.old
                .as_ref()
                .map_or_else(|| "/dev/null".into(), |_| format!("a/{old}")),
            self.new
                .as_ref()
                .map_or_else(|| "/dev/null".into(), |_| format!("b/{new}")),
        );
        if !out.push(&header) {
            return Ok(false);
        }
        // The file lines only appear when there are hunks, as with Git.
        let mut hunks = String::new();
        let mut room = out.budget.saturating_sub(files.len());
        let diff = self.diff(
            repo,
            cache,
            Some(&mut PatchWriter {
                out: &mut hunks,
                budget: &mut room,
            }),
        )?;
        match diff {
            // The hunks that fit were kept within the room left after the
            // file lines.
            None => {
                out.push(&files);
                out.push(&hunks);
                Ok(false)
            }
            Some(LineDiff::Binary) => {
                let left = self
                    .old
                    .as_ref()
                    .map_or_else(|| "/dev/null".into(), |_| format!("a/{old}"));
                let right = self
                    .new
                    .as_ref()
                    .map_or_else(|| "/dev/null".into(), |_| format!("b/{new}"));
                Ok(out.push(&format!("Binary files {left} and {right} differ\n")))
            }
            Some(LineDiff::Text(_)) if !hunks.is_empty() => {
                Ok(out.push(&files) && out.push(&hunks))
            }
            Some(_) => Ok(true),
        }
    }
}

/// Git's octal notation for a tree entry's mode.
const fn octal(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Tree => "040000",
        EntryKind::Blob => "100644",
        EntryKind::BlobExecutable => "100755",
        EntryKind::Link => "120000",
        EntryKind::Commit => "160000",
    }
}

/// Appends patch text while it fits in a byte budget.
struct PatchWriter<'a> {
    out: &'a mut String,
    budget: &'a mut usize,
}

impl PatchWriter<'_> {
    /// Appends `text` if it fits.
    fn push(&mut self, text: &str) -> bool {
        if text.len() > *self.budget {
            *self.budget = 0;
            return false;
        }
        *self.budget -= text.len();
        self.out.push_str(text);
        true
    }
}

/// Git's form of one side of a hunk range: the line count is left out when it
/// is one, and an empty side starts before its first line.
fn range(start: u32, len: u32) -> String {
    match len {
        0 => format!("{},0", start.saturating_sub(1)),
        1 => start.to_string(),
        len => format!("{start},{len}"),
    }
}

impl ConsumeHunk for &mut PatchWriter<'_> {
    type Out = ();

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        let full = || io::Error::from(io::ErrorKind::StorageFull);
        let header = format!(
            "@@ -{} +{} @@\n",
            range(header.before_hunk_start, header.before_hunk_len),
            range(header.after_hunk_start, header.after_hunk_len)
        );
        if !self.push(&header) {
            return Err(full());
        }
        let mut line = String::new();
        for (kind, text) in lines {
            line.clear();
            line.push(match kind {
                DiffLineKind::Context => ' ',
                DiffLineKind::Add => '+',
                DiffLineKind::Remove => '-',
            });
            line.push_str(&text.to_str_lossy());
            line.push('\n');
            if !self.push(&line) {
                return Err(full());
            }
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {}
}

/// The summary's shared limits on files, path bytes, and bytes diffed.
struct SummaryBudget {
    files_remaining: usize,
    path_bytes: usize,
    summary_bytes: u64,
    stats: LineStats,
    incomplete: bool,
}

impl SummaryBudget {
    const fn new() -> Self {
        Self {
            files_remaining: MAX_FILES,
            path_bytes: MAX_PATH_BYTES,
            summary_bytes: MAX_SUMMARY_BYTES,
            stats: LineStats {
                added: 0,
                removed: 0,
            },
            incomplete: false,
        }
    }

    fn summarize(
        &mut self,
        repo: &gix::Repository,
        cache: &mut Platform,
        deltas: &[Delta],
        cancel: &Cancel,
    ) -> Result<Vec<ChangedFile>, Error> {
        let mut files = Vec::new();
        for delta in deltas {
            cancel.check()?;
            if self.files_remaining == 0 {
                self.incomplete = true;
                break;
            }
            let path_len = delta.old.as_ref().map_or(0, |side| side.path.len())
                + delta.new.as_ref().map_or(0, |side| side.path.len());
            if path_len > self.path_bytes {
                self.incomplete = true;
                break;
            }
            self.files_remaining -= 1;
            self.path_bytes -= path_len;

            let size = |side: &Option<Side>| side.as_ref().map_or(Ok(0), |side| side.size(repo));
            let (old_bytes, new_bytes) = (size(&delta.old)?, size(&delta.new)?);
            let bytes = old_bytes.saturating_add(new_bytes);
            let limited = old_bytes.max(new_bytes) > MAX_FILE_BYTES || bytes > self.summary_bytes;
            let stats = if limited || delta.kind == FileKind::Conflicted {
                None
            } else {
                self.summary_bytes -= bytes;
                match delta.diff(repo, cache, None)? {
                    Some(LineDiff::Text(stats)) => {
                        self.stats.added += stats.added;
                        self.stats.removed += stats.removed;
                        Some(stats)
                    }
                    Some(LineDiff::Binary | LineDiff::None) | None => Some(LineStats::default()),
                }
            };
            self.incomplete |= limited;
            let path = |side: &Option<Side>| {
                side.as_ref()
                    .map(|side| PathBuf::from(path_bytes(&side.path)))
            };
            files.push(ChangedFile {
                old_path: path(&delta.old),
                new_path: path(&delta.new),
                kind: delta.kind,
                incomplete: limited,
                stats,
            });
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, process::Command};

    use tempfile::tempdir;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git(dir, &["init", "-b", "main"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["config", "user.email", "test@example.com"]);
    }

    fn commit_all(dir: &Path, message: &str) {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-m", message]);
    }

    #[tokio::test]
    async fn patches_split_staged_and_unstaged_within_budget() {
        let dir = tempdir().expect("tempdir");
        init_repo(dir.path());
        fs::write(dir.path().join("a.txt"), "one\n").expect("write a");
        commit_all(dir.path(), "initial");
        fs::write(dir.path().join("a.txt"), "one\ntwo\n").expect("modify a");
        git(dir.path(), &["add", "a.txt"]);
        fs::write(dir.path().join("b.txt"), "new\n").expect("write b");

        let cancel = CancellationToken::new();
        let repo = Repository::discover(dir.path(), &cancel)
            .await
            .expect("discover");
        let patches = repo.patches(64 * 1024, &cancel).await.expect("patches");
        assert!(!patches.truncated);
        assert!(patches.staged.contains("diff --git a/a.txt b/a.txt"));
        assert!(patches.staged.contains("\n+two\n"));
        assert!(patches.unstaged.contains("b/b.txt"));
        assert!(patches.unstaged.contains("\n+new\n"));

        let cut = repo.patches(40, &cancel).await.expect("patches");
        assert!(cut.truncated);
        assert!(cut.staged.len() + cut.unstaged.len() <= 40);
    }

    #[tokio::test]
    async fn separates_staged_unstaged_and_untracked_changes() {
        let dir = tempdir().expect("tempdir");
        init_repo(dir.path());
        fs::write(dir.path().join("tracked.txt"), "one\ntwo\n").expect("write tracked");
        fs::write(dir.path().join("both.txt"), "alpha\nbeta\n").expect("write both");
        commit_all(dir.path(), "initial");

        // Stage a modification to tracked.txt
        fs::write(dir.path().join("tracked.txt"), "one\ntwo\nthree\n").expect("modify tracked");
        // Stage a modification to both.txt, then edit it again in workdir
        fs::write(dir.path().join("both.txt"), "alpha\nbeta\ngamma\n").expect("modify both");
        git(dir.path(), &["add", "tracked.txt", "both.txt"]);
        fs::write(dir.path().join("both.txt"), "alpha\nbeta\ngamma\ndelta\n")
            .expect("re-modify both");

        // Add an untracked file
        fs::write(dir.path().join("notes.md"), "hello\nworld\n").expect("write untracked");

        let cancel = CancellationToken::new();
        let repo = Repository::discover(dir.path(), &cancel)
            .await
            .expect("discover");
        let changes = repo.changes(&cancel).await.expect("changes");

        assert_eq!(changes.staged.len(), 2);
        assert!(changes.staged.iter().any(|f| {
            f.new_path.as_deref() == Some(Path::new("tracked.txt"))
                && f.kind == FileKind::Modified
                && f.stats
                    == Some(LineStats {
                        added: 1,
                        removed: 0,
                    })
        }));
        assert!(changes.staged.iter().any(|f| {
            f.new_path.as_deref() == Some(Path::new("both.txt"))
                && f.kind == FileKind::Modified
                && f.stats
                    == Some(LineStats {
                        added: 1,
                        removed: 0,
                    })
        }));

        assert_eq!(changes.unstaged.len(), 2);
        assert!(changes.unstaged.iter().any(|f| {
            f.new_path.as_deref() == Some(Path::new("both.txt"))
                && f.kind == FileKind::Modified
                && f.stats
                    == Some(LineStats {
                        added: 1,
                        removed: 0,
                    })
        }));
        assert!(changes.unstaged.iter().any(|f| {
            f.new_path.as_deref() == Some(Path::new("notes.md"))
                && f.kind == FileKind::Untracked
                && f.stats
                    == Some(LineStats {
                        added: 2,
                        removed: 0,
                    })
        }));
        assert_eq!(
            changes.stats,
            LineStats {
                added: 5,
                removed: 0
            }
        );
        assert!(!changes.incomplete);
    }

    #[tokio::test]
    async fn handles_unborn_head_with_staged_and_untracked_files() {
        let dir = tempdir().expect("tempdir");
        init_repo(dir.path());
        fs::write(dir.path().join("staged.rs"), "fn main() {}\n").expect("write staged");
        fs::write(dir.path().join("untracked.rs"), "pub fn hi() {}\n").expect("write untracked");
        git(dir.path(), &["add", "staged.rs"]);

        let cancel = CancellationToken::new();
        let repo = Repository::discover(dir.path(), &cancel)
            .await
            .expect("discover");
        let changes = repo.changes(&cancel).await.expect("changes");

        assert_eq!(changes.staged.len(), 1);
        assert_eq!(changes.staged[0].kind, FileKind::Added);
        assert_eq!(
            changes.staged[0].new_path.as_deref(),
            Some(Path::new("staged.rs"))
        );
        assert_eq!(changes.unstaged.len(), 1);
        assert_eq!(changes.unstaged[0].kind, FileKind::Untracked);
        assert_eq!(
            changes.unstaged[0].new_path.as_deref(),
            Some(Path::new("untracked.rs"))
        );
    }
}
