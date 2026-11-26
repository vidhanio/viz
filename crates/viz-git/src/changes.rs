//! Bounded working-tree change summaries, including staged and untracked files.

use std::path::PathBuf;

use git2::{Delta, DiffFindOptions, DiffOptions, FileMode, Patch};
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, check, repository::head_unborn};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_PATCH_INPUT: i64 = MAX_FILE_BYTES.cast_signed();
const MAX_SUMMARY_BYTES: u64 = 16 * MAX_FILE_BYTES;
const MAX_FILES: usize = 1_000;
const MAX_PATH_BYTES: usize = 128 * 1024;
const MAX_RENAME_CANDIDATES: usize = 200;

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
    pub files: Vec<ChangedFile>,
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

impl Repository {
    /// Returns the current branch, if HEAD is attached.
    ///
    /// # Errors
    /// Returns an error if the repository or HEAD cannot be read.
    pub async fn branch(&self, cancel: &CancellationToken) -> Result<Option<String>, Error> {
        self.read(cancel, |repo, _| {
            if head_unborn(repo)? {
                return Ok(repo
                    .find_reference("HEAD")?
                    .symbolic_target()?
                    .and_then(|name| name.strip_prefix("refs/heads/"))
                    .map(str::to_owned));
            }
            Ok(repo
                .head()?
                .name()?
                .strip_prefix("refs/heads/")
                .map(str::to_owned))
        })
        .await
    }

    /// Compares the index and working tree together against HEAD.
    ///
    /// # Errors
    /// Returns an error when the repository cannot be read.
    pub async fn changes(&self, cancel: &CancellationToken) -> Result<Changes, Error> {
        self.read(cancel, |repo, cancel| {
            let tree = if head_unborn(repo)? {
                None
            } else {
                Some(repo.head()?.peel_to_tree()?)
            };
            let mut options = DiffOptions::new();
            options
                .include_typechange(true)
                .include_untracked(true)
                .recurse_untracked_dirs(true)
                .show_untracked_content(true)
                .max_size(MAX_PATCH_INPUT)
                .context_lines(0);
            let mut diff =
                repo.diff_tree_to_workdir_with_index(tree.as_ref(), Some(&mut options))?;
            check(cancel)?;
            let odb = repo.odb()?;
            let mut incomplete = diff.deltas().len() > MAX_FILES;
            if !incomplete {
                let (sources, targets, bytes) = rename_candidates(&odb, &diff)?;
                if sources > 0 && targets > 0 {
                    if sources.max(targets) > MAX_RENAME_CANDIDATES || bytes > MAX_SUMMARY_BYTES {
                        incomplete = true;
                    } else {
                        diff.find_similar(Some(
                            DiffFindOptions::new()
                                .renames(true)
                                .for_untracked(true)
                                .rename_limit(MAX_RENAME_CANDIDATES),
                        ))?;
                    }
                }
            }
            let mut path_budget = MAX_PATH_BYTES;
            let mut budget = MAX_SUMMARY_BYTES;
            let mut stats = LineStats::default();
            let mut files = Vec::new();
            for (index, delta) in diff.deltas().take(MAX_FILES).enumerate() {
                check(cancel)?;
                let old = delta.old_file();
                let new = delta.new_file();
                let path_bytes = old.path_bytes().map_or(0, <[u8]>::len)
                    + new.path_bytes().map_or(0, <[u8]>::len);
                if path_bytes > path_budget {
                    incomplete = true;
                    break;
                }
                path_budget -= path_bytes;
                let old_bytes = file_size(&odb, &old)?;
                let new_bytes = new.size();
                let bytes = old_bytes.saturating_add(new_bytes);
                let limited = old_bytes.max(new_bytes) > MAX_FILE_BYTES || bytes > budget;
                let counts = if limited || delta.status() == Delta::Conflicted {
                    None
                } else {
                    budget -= bytes;
                    Patch::from_diff(&diff, index)?
                        .map(|patch| {
                            let (_, added, removed) = patch.line_stats()?;
                            stats.added += added;
                            stats.removed += removed;
                            Ok::<_, git2::Error>(LineStats { added, removed })
                        })
                        .transpose()?
                };
                incomplete |= limited;
                files.push(ChangedFile {
                    old_path: old
                        .exists()
                        .then(|| old.path().map(PathBuf::from))
                        .flatten(),
                    new_path: new
                        .exists()
                        .then(|| new.path().map(PathBuf::from))
                        .flatten(),
                    kind: match delta.status() {
                        Delta::Added => FileKind::Added,
                        Delta::Deleted => FileKind::Deleted,
                        Delta::Modified => FileKind::Modified,
                        Delta::Renamed => FileKind::Renamed,
                        Delta::Copied => FileKind::Copied,
                        Delta::Typechange => FileKind::TypeChanged,
                        Delta::Conflicted => FileKind::Conflicted,
                        Delta::Untracked => FileKind::Untracked,
                        _ => FileKind::Other,
                    },
                    incomplete: limited,
                    stats: counts,
                });
            }
            Ok(Changes {
                files,
                stats,
                incomplete,
            })
        })
        .await
    }
}

fn file_size(odb: &git2::Odb<'_>, file: &git2::DiffFile<'_>) -> Result<u64, git2::Error> {
    if file.size() == 0
        && file.is_valid_id()
        && !file.id().is_zero()
        && !matches!(file.mode(), FileMode::Commit | FileMode::Tree)
    {
        return Ok(odb.read_header(file.id())?.0 as u64);
    }
    Ok(file.size())
}

fn rename_candidates(
    odb: &git2::Odb<'_>,
    diff: &git2::Diff<'_>,
) -> Result<(usize, usize, u64), Error> {
    let mut sources = 0;
    let mut targets = 0;
    let mut bytes = 0_u64;
    for delta in diff.deltas() {
        match delta.status() {
            Delta::Deleted => {
                sources += 1;
                bytes = bytes.saturating_add(file_size(odb, &delta.old_file())?);
            }
            Delta::Added | Delta::Untracked => {
                targets += 1;
                bytes = bytes.saturating_add(delta.new_file().size());
            }
            _ => {}
        }
    }
    Ok((sources, targets, bytes))
}
