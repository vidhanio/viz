//! Bounded, ignore-aware file and directory lookup with top-K scoring.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashSet},
    path::{Path, PathBuf},
};

use ignore::WalkBuilder;
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use tokio_util::sync::CancellationToken;

use crate::{Error, bytes_path, command, fast_head_branch, run};

const MAX_ENTRIES_PER_ROOT: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathKind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
    pub path: PathBuf,
    pub kind: PathKind,
    pub score: u32,
    /// Sorted character indices in the display path, for highlighting.
    pub positions: Vec<u32>,
}

type Ranked = (Reverse<u32>, PathBuf, PathKind);

/// Find files and directories under `root`, best score first.
///
/// Inside a checkout this scores the tracked files and the untracked files Git
/// does not ignore, as `git ls-files --cached --others --exclude-standard`
/// lists them. Outside Git it falls back to one `ignore` walk.
///
/// # Errors
/// Returns an error if the root cannot be read, Git fails, or the request is
/// cancelled.
pub async fn find_files(
    root: &Path,
    query: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<FileMatch>, Error> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let root = tokio::fs::canonicalize(root).await?;
    let tracked = if fast_head_branch(&root)?.is_some() {
        Some(git_files(&root, cancel).await?)
    } else {
        None
    };
    let query = query.to_owned();
    let child = cancel.child_token();
    let _guard = child.clone().drop_guard();
    let matches =
        tokio::task::spawn_blocking(move || scan(&root, &query, limit, tracked.as_deref(), &child))
            .await??;
    Ok(matches)
}

async fn git_files(root: &Path, cancel: &CancellationToken) -> Result<Vec<PathBuf>, Error> {
    let mut git = command(root);
    git.args([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--deduplicate",
    ]);
    let output = run(git, cancel).await?;
    Ok(output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(bytes_path)
        .collect())
}

fn scan(
    root: &Path,
    query: &str,
    limit: usize,
    tracked: Option<&[PathBuf]>,
    cancel: &CancellationToken,
) -> Result<Vec<FileMatch>, Error> {
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut scan = Scan {
        pattern: &pattern,
        matcher: Matcher::new(Config::DEFAULT.match_paths()),
        utf32: Vec::new(),
        selected: BinaryHeap::new(),
        limit,
    };
    let mut seen = HashSet::new();
    if let Some(paths) = tracked {
        scan.tracked(paths, &mut seen, cancel)?;
    } else {
        scan.walk(root, cancel)?;
    }
    Ok(scan.finish())
}

/// The best matches so far.
struct Scan<'a> {
    pattern: &'a Pattern,
    matcher: Matcher,
    utf32: Vec<char>,
    selected: BinaryHeap<Ranked>,
    limit: usize,
}

impl Scan<'_> {
    fn push(&mut self, display: &str, kind: PathKind) {
        if let Some(score) = self
            .pattern
            .score(Utf32Str::new(display, &mut self.utf32), &mut self.matcher)
        {
            self.selected
                .push((Reverse(score), PathBuf::from(display), kind));
            if self.selected.len() > self.limit {
                self.selected.pop();
            }
        }
    }

    /// Scores `display` and its parent directories.
    fn record(&mut self, display: &str, seen: &mut HashSet<String>) {
        self.push(display, PathKind::File);
        let mut cursor = display;
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if !seen.insert(parent.to_owned()) {
                break;
            }
            self.push(parent, PathKind::Directory);
            cursor = parent;
        }
    }

    fn tracked(
        &mut self,
        paths: &[PathBuf],
        seen: &mut HashSet<String>,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        for (index, path) in paths.iter().take(MAX_ENTRIES_PER_ROOT).enumerate() {
            if index.is_multiple_of(1024) && cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if let Some(display) = path.to_str() {
                self.record(display, seen);
            }
        }
        Ok(())
    }

    fn walk(&mut self, root: &Path, cancel: &CancellationToken) -> Result<(), Error> {
        let mut builder = WalkBuilder::new(root);
        builder
            .require_git(false)
            .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
        for (count, entry) in builder.build().enumerate() {
            if count.is_multiple_of(256) && cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if count >= MAX_ENTRIES_PER_ROOT {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if entry.depth() == 0 {
                continue;
            }
            let Some(kind) = entry.file_type() else {
                continue;
            };
            if !(kind.is_dir() || kind.is_file() || kind.is_symlink()) {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(root) else {
                return Err(Error::Invalid("walk path"));
            };
            let Some(display) = relative.to_str() else {
                continue;
            };
            self.push(
                display,
                if kind.is_dir() {
                    PathKind::Directory
                } else {
                    PathKind::File
                },
            );
        }
        Ok(())
    }

    fn finish(self) -> Vec<FileMatch> {
        let Self {
            pattern,
            mut matcher,
            mut utf32,
            selected,
            ..
        } = self;
        selected
            .into_sorted_vec()
            .into_iter()
            .map(|(Reverse(score), path, kind)| {
                let display = path.to_string_lossy();
                let mut positions = Vec::new();
                pattern.indices(
                    Utf32Str::new(&display, &mut utf32),
                    &mut matcher,
                    &mut positions,
                );
                positions.sort_unstable();
                positions.dedup();
                FileMatch {
                    path,
                    kind,
                    score,
                    positions,
                }
            })
            .collect()
    }
}
