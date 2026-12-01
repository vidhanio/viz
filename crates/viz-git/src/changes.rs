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

    /// Summarizes staged (HEAD vs index) and unstaged (index vs working tree,
    /// including untracked files) changes separately within bounded budgets.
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
            let odb = repo.odb()?;
            let mut budget = DiffBudget::new();

            let mut staged_options = DiffOptions::new();
            staged_options
                .include_typechange(true)
                .max_size(MAX_PATCH_INPUT)
                .context_lines(0);
            let mut staged_diff =
                repo.diff_tree_to_index(tree.as_ref(), None, Some(&mut staged_options))?;
            check(cancel)?;
            let staged = collect_diff(
                &odb,
                &mut staged_diff,
                DiffScope::Staged,
                &mut budget,
                cancel,
            )?;

            let mut unstaged_options = DiffOptions::new();
            unstaged_options
                .include_typechange(true)
                .include_untracked(true)
                .recurse_untracked_dirs(true)
                .show_untracked_content(true)
                .max_size(MAX_PATCH_INPUT)
                .context_lines(0);
            let mut unstaged_diff =
                repo.diff_index_to_workdir(None, Some(&mut unstaged_options))?;
            check(cancel)?;
            let unstaged = collect_diff(
                &odb,
                &mut unstaged_diff,
                DiffScope::Unstaged,
                &mut budget,
                cancel,
            )?;

            Ok(Changes {
                staged,
                unstaged,
                stats: budget.stats,
                incomplete: budget.incomplete,
            })
        })
        .await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffScope {
    Staged,
    Unstaged,
}

struct DiffBudget {
    files_remaining: usize,
    path_bytes: usize,
    summary_bytes: u64,
    stats: LineStats,
    incomplete: bool,
}

impl DiffBudget {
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
}

fn collect_diff(
    odb: &git2::Odb<'_>,
    diff: &mut git2::Diff<'_>,
    scope: DiffScope,
    budget: &mut DiffBudget,
    cancel: &CancellationToken,
) -> Result<Vec<ChangedFile>, Error> {
    if diff.deltas().len() > budget.files_remaining {
        budget.incomplete = true;
    } else {
        let (sources, targets, bytes) = rename_candidates(odb, diff)?;
        if sources > 0 && targets > 0 {
            if sources.max(targets) > MAX_RENAME_CANDIDATES || bytes > MAX_SUMMARY_BYTES {
                budget.incomplete = true;
            } else {
                let mut find = DiffFindOptions::new();
                find.renames(true).rename_limit(MAX_RENAME_CANDIDATES);
                if scope == DiffScope::Unstaged {
                    find.for_untracked(true);
                }
                diff.find_similar(Some(&mut find))?;
            }
        }
    }

    let mut files = Vec::new();
    for (index, delta) in diff.deltas().enumerate() {
        check(cancel)?;
        // Unresolved merge conflicts belong in the unstaged/conflicts group
        // rather than staged changes so they are not duplicated across both
        // sections.
        if scope == DiffScope::Staged && delta.status() == Delta::Conflicted {
            continue;
        }
        if budget.files_remaining == 0 {
            budget.incomplete = true;
            break;
        }
        let old = delta.old_file();
        let new = delta.new_file();
        let path_bytes =
            old.path_bytes().map_or(0, <[u8]>::len) + new.path_bytes().map_or(0, <[u8]>::len);
        if path_bytes > budget.path_bytes {
            budget.incomplete = true;
            break;
        }
        budget.files_remaining -= 1;
        budget.path_bytes -= path_bytes;

        let old_bytes = file_size(odb, &old)?;
        let new_bytes = file_size(odb, &new)?;
        let bytes = old_bytes.saturating_add(new_bytes);
        let limited = old_bytes.max(new_bytes) > MAX_FILE_BYTES || bytes > budget.summary_bytes;
        let counts = if limited || delta.status() == Delta::Conflicted {
            None
        } else {
            budget.summary_bytes -= bytes;
            Patch::from_diff(diff, index)?
                .map(|patch| {
                    let (_, added, removed) = patch.line_stats()?;
                    budget.stats.added += added;
                    budget.stats.removed += removed;
                    Ok::<_, git2::Error>(LineStats { added, removed })
                })
                .transpose()?
        };
        budget.incomplete |= limited;

        let (old_path, new_path) = if delta.status() == Delta::Conflicted {
            (None, new.path().or_else(|| old.path()).map(PathBuf::from))
        } else {
            (
                old.exists()
                    .then(|| old.path().map(PathBuf::from))
                    .flatten(),
                new.exists()
                    .then(|| new.path().map(PathBuf::from))
                    .flatten(),
            )
        };
        files.push(ChangedFile {
            old_path,
            new_path,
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
    Ok(files)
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
                bytes = bytes.saturating_add(file_size(odb, &delta.new_file())?);
            }
            _ => {}
        }
    }
    Ok((sources, targets, bytes))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use git2::Signature;
    use tempfile::tempdir;

    use super::*;

    fn commit_all(repo: &git2::Repository, message: &str) {
        let mut index = repo.index().expect("open index");
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .expect("stage all");
        index.write().expect("write index");
        let tree_id = index.write_tree().expect("write tree");
        let tree = repo.find_tree(tree_id).expect("find tree");
        let sig = Signature::now("Test", "test@example.com").expect("signature");
        let parents: Vec<git2::Commit<'_>> = repo
            .head()
            .ok()
            .and_then(|head| head.peel_to_commit().ok())
            .into_iter()
            .collect();
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .expect("commit");
    }

    #[tokio::test]
    async fn separates_staged_unstaged_and_untracked_changes() {
        let dir = tempdir().expect("tempdir");
        let raw = git2::Repository::init(dir.path()).expect("init repo");
        fs::write(dir.path().join("tracked.txt"), "one\ntwo\n").expect("write tracked");
        fs::write(dir.path().join("both.txt"), "alpha\nbeta\n").expect("write both");
        commit_all(&raw, "initial");

        // Stage a modification to tracked.txt
        fs::write(dir.path().join("tracked.txt"), "one\ntwo\nthree\n").expect("modify tracked");
        // Stage a modification to both.txt, then edit it again in workdir
        fs::write(dir.path().join("both.txt"), "alpha\nbeta\ngamma\n").expect("modify both");
        let mut index = raw.index().expect("index");
        index
            .add_path(Path::new("tracked.txt"))
            .expect("stage tracked");
        index.add_path(Path::new("both.txt")).expect("stage both");
        index.write().expect("write index");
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
        let raw = git2::Repository::init(dir.path()).expect("init repo");
        fs::write(dir.path().join("staged.rs"), "fn main() {}\n").expect("write staged");
        fs::write(dir.path().join("untracked.rs"), "pub fn hi() {}\n").expect("write untracked");
        let mut index = raw.index().expect("index");
        index
            .add_path(Path::new("staged.rs"))
            .expect("stage staged.rs");
        index.write().expect("write index");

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
