//! Single-pass ignore-aware file and directory lookup with bounded top-K
//! scoring and zero global caching.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashSet},
    path::{Path, PathBuf},
};

use gix::{
    bstr::{BString, ByteSlice},
    dir::{entry, walk::EmissionMode},
};
use ignore::WalkBuilder;
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use tokio_util::sync::CancellationToken;

use crate::{Cancel, Error, blocking};

const MAX_ENTRIES_PER_ROOT: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    File,
    Directory,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
    pub path: PathBuf,
    pub kind: PathKind,
    pub score: u32,
    /// Sorted grapheme indices in the display path, for highlighting.
    pub positions: Vec<u32>,
}

type Ranked = (Reverse<u32>, PathBuf, bool, String);

/// Find files and directories relative to a root, ordered by descending score
/// then path.
///
/// Inside a Git checkout, scores the tracked files and the untracked ones Git
/// doesn't ignore (as `git ls-files --cached --others --exclude-standard`
/// lists them) into a bounded top-K heap. Outside Git, falls back to a
/// single-pass `ignore::WalkBuilder` scan.
///
/// # Errors
/// Returns an error if walking the root fails or the request is cancelled.
pub async fn find_files(
    root: &Path,
    query: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Vec<FileMatch>, Error> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let canonical = tokio::fs::canonicalize(root).await?;
    let query = query.to_owned();
    blocking(cancel, move |cancel| {
        let pattern = Pattern::parse(&query, CaseMatching::Smart, Normalization::Smart);
        let mut scan = Scan {
            pattern: &pattern,
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            utf32: Vec::new(),
            selected: BinaryHeap::new(),
            limit,
        };
        if !scan.git(&canonical, cancel)? {
            scan.walk(&canonical, cancel)?;
        }
        let Scan {
            mut matcher,
            mut utf32,
            selected,
            ..
        } = scan;
        Ok(finalize_matches(
            selected,
            &pattern,
            &mut matcher,
            &mut utf32,
        ))
    })
    .await
}

fn finalize_matches(
    selected: BinaryHeap<Ranked>,
    pattern: &Pattern,
    matcher: &mut Matcher,
    utf32: &mut Vec<char>,
) -> Vec<FileMatch> {
    selected
        .into_sorted_vec()
        .into_iter()
        .map(|(Reverse(score), path, directory, display)| {
            let mut positions = Vec::new();
            pattern.indices(Utf32Str::new(&display, utf32), matcher, &mut positions);
            positions.sort_unstable();
            positions.dedup();
            FileMatch {
                path,
                kind: if directory {
                    PathKind::Directory
                } else {
                    PathKind::File
                },
                score,
                positions,
            }
        })
        .collect()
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
    fn push(&mut self, display: &str, directory: bool) {
        push_candidate(
            display,
            directory,
            self.pattern,
            &mut self.matcher,
            &mut self.utf32,
            &mut self.selected,
            self.limit,
        );
    }

    /// Scores the files Git knows under `root`, and their directories.
    /// Returns `false` when `root` isn't in a Git checkout.
    fn git(&mut self, root: &Path, cancel: &Cancel) -> Result<bool, Error> {
        if crate::fast_head_branch(root).is_none() {
            return Ok(false);
        }
        let Ok(repo) = gix::discover(root) else {
            return Ok(false);
        };
        let Some(workdir) = repo.workdir().and_then(|dir| dir.canonicalize().ok()) else {
            return Ok(false);
        };
        let Some(prefix) = root
            .strip_prefix(&workdir)
            .ok()
            .and_then(Path::to_str)
            .map(|prefix| prefix.replace('\\', "/"))
        else {
            return Ok(false);
        };
        let prefix = if prefix.is_empty() {
            prefix
        } else {
            format!("{prefix}/")
        };
        let mut seen_dirs = HashSet::new();
        let mut count = 0;
        let mut record = |scan: &mut Self, path: &[u8]| {
            let Some(display) = path
                .strip_prefix(prefix.as_bytes())
                .and_then(|path| path.to_str().ok())
            else {
                return true;
            };
            count += 1;
            scan.record(display, &mut seen_dirs);
            count < MAX_ENTRIES_PER_ROOT
        };

        let index = repo.index_or_empty()?;
        let entries = if prefix.is_empty() {
            index.entries()
        } else {
            index
                .prefixed_entries(prefix.as_bytes().as_bstr())
                .unwrap_or(&[])
        };
        let mut last: Option<&[u8]> = None;
        for (n, entry) in entries.iter().enumerate() {
            if n.is_multiple_of(1024) {
                cancel.check()?;
            }
            let path = entry.path(&index).as_bytes();
            if last == Some(path) {
                continue;
            }
            last = Some(path);
            if !record(self, path) {
                return Ok(true);
            }
        }

        let patterns: Vec<BString> = if prefix.is_empty() {
            Vec::new()
        } else {
            vec![prefix.clone().into()]
        };
        let options = repo
            .dirwalk_options()?
            .emit_untracked(EmissionMode::Matching)
            .emit_ignored(None)
            .recurse_repositories(false);
        let walk = repo.dirwalk_iter(
            index.clone(),
            patterns,
            cancel.shared_flag().into(),
            options,
        )?;
        for item in walk {
            cancel.check()?;
            let item = item?;
            let untracked_file = item.entry.status == entry::Status::Untracked
                && matches!(
                    item.entry.disk_kind,
                    Some(entry::Kind::File | entry::Kind::Symlink)
                );
            if untracked_file && !record(self, item.entry.rela_path.as_bytes()) {
                break;
            }
        }
        Ok(true)
    }

    /// Scores `display` and each of its directories not yet seen.
    fn record(&mut self, display: &str, seen_dirs: &mut HashSet<String>) {
        self.push(display, false);
        let mut cursor = display;
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if !seen_dirs.insert(parent.to_owned()) {
                break;
            }
            self.push(parent, true);
            cursor = parent;
        }
    }

    /// Scores everything under `root` that ignore files don't exclude.
    fn walk(&mut self, root: &Path, cancel: &Cancel) -> Result<(), Error> {
        std::fs::metadata(root)?;
        let mut walk = WalkBuilder::new(root);
        walk.require_git(false)
            .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
        for (count, entry) in walk.build().enumerate() {
            if count.is_multiple_of(256) {
                cancel.check()?;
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
            let path = entry
                .path()
                .strip_prefix(root)
                .map_err(|_| Error::Invalid("walk path"))?;
            let Some(display) = path.to_str() else {
                continue;
            };
            self.push(display, kind.is_dir());
        }
        Ok(())
    }
}

fn push_candidate(
    display: &str,
    directory: bool,
    pattern: &Pattern,
    matcher: &mut Matcher,
    utf32: &mut Vec<char>,
    selected: &mut BinaryHeap<Ranked>,
    limit: usize,
) {
    if let Some(score) = pattern.score(Utf32Str::new(display, utf32), matcher) {
        selected.push((
            Reverse(score),
            PathBuf::from(display),
            directory,
            display.to_owned(),
        ));
        if selected.len() > limit {
            selected.pop();
        }
    }
}
