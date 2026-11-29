//! Single-pass ignore-aware file and directory lookup with bounded top-K
//! scoring and zero global caching.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
};

use ignore::WalkBuilder;
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio_util::sync::CancellationToken;

use crate::{
    Error, blocking, check,
    command::{COMMAND_TIMEOUT, git, kill_group, wrap},
};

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
/// Inside a Git checkout, streams `git ls-files -z --cached --others
/// --exclude-standard` directly into a bounded top-K heap without buffering the
/// full repository listing in memory. Outside Git, falls back to a single-pass
/// `ignore::WalkBuilder` scan.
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
    check(cancel)?;
    let canonical = tokio::fs::canonicalize(root).await?;
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let mut utf32 = Vec::new();
    let mut selected = BinaryHeap::new();

    let handled = scan_git_files(
        &canonical,
        &pattern,
        &mut matcher,
        &mut utf32,
        &mut selected,
        limit,
        cancel,
    )
    .await?;

    if handled {
        return Ok(finalize_matches(
            selected,
            &pattern,
            &mut matcher,
            &mut utf32,
        ));
    }

    let query = query.to_owned();
    blocking(cancel, move |cancel| {
        let pattern = Pattern::parse(&query, CaseMatching::Smart, Normalization::Smart);
        let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
        let mut utf32 = Vec::new();
        let mut selected = BinaryHeap::new();
        scan_walk(
            &canonical,
            &pattern,
            &mut matcher,
            &mut utf32,
            &mut selected,
            limit,
            cancel,
        )?;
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

/// Streams `git ls-files -z` through the shared Git subprocess wrapper when
/// `root` sits inside a Git repository, returning `Ok(true)` if Git handled the
/// scan or `Ok(false)` to fall back to `ignore::WalkBuilder`.
async fn scan_git_files(
    root: &Path,
    pattern: &Pattern,
    matcher: &mut Matcher,
    utf32: &mut Vec<char>,
    selected: &mut BinaryHeap<Ranked>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<bool, Error> {
    let root_for_head = root.to_owned();
    let in_git = blocking(cancel, move |_| {
        Ok(crate::fast_head_branch(&root_for_head).is_some())
    })
    .await?;
    if !in_git {
        return Ok(false);
    }

    let mut command = git(root);
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "ls-files",
            "-z",
            "--deduplicate",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = wrap(command).spawn() else {
        return Ok(false);
    };
    let Some(stdout) = child.stdout().take() else {
        kill_group(&mut child).await;
        return Ok(false);
    };

    let deadline = tokio::time::Instant::now() + COMMAND_TIMEOUT;
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::with_capacity(256);
    let mut seen_dirs = HashSet::<String>::new();
    let mut last_file = String::new();
    let mut count = 0usize;

    loop {
        buf.clear();
        let read = tokio::select! {
            () = cancel.cancelled() => {
                kill_group(&mut child).await;
                return Err(Error::Cancelled);
            }
            () = tokio::time::sleep_until(deadline) => {
                kill_group(&mut child).await;
                return Err(Error::Invalid("git command timed out"));
            }
            read = reader.read_until(0, &mut buf) => read,
        };
        match read {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                kill_group(&mut child).await;
                return Err(error.into());
            }
        }
        count += 1;
        if count > MAX_ENTRIES_PER_ROOT {
            kill_group(&mut child).await;
            return Ok(true);
        }
        if count.is_multiple_of(1024) {
            tokio::task::yield_now().await;
        }
        let Ok(display) = std::str::from_utf8(buf.strip_suffix(&[0]).unwrap_or(&buf)) else {
            continue;
        };
        if display != last_file {
            last_file.clear();
            last_file.push_str(display);
            record_git_path(
                display,
                &mut seen_dirs,
                pattern,
                matcher,
                utf32,
                selected,
                limit,
            );
        }
    }

    if !wait_git_child(&mut child, deadline, cancel).await? {
        selected.clear();
        return Ok(false);
    }
    Ok(true)
}

async fn wait_git_child(
    child: &mut Box<dyn process_wrap::tokio::ChildWrapper>,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> Result<bool, Error> {
    let result = tokio::select! {
        () = cancel.cancelled() => Err(Error::Cancelled),
        status = tokio::time::timeout_at(deadline, child.wait()) => status.map_or_else(
            |_| Err(Error::Invalid("git command timed out")),
            |status| status.map_err(Error::from),
        ),
    };
    match result {
        Ok(status) => Ok(status.success()),
        Err(error) => {
            kill_group(child).await;
            Err(error)
        }
    }
}

fn record_git_path(
    display: &str,
    seen_dirs: &mut HashSet<String>,
    pattern: &Pattern,
    matcher: &mut Matcher,
    utf32: &mut Vec<char>,
    selected: &mut BinaryHeap<Ranked>,
    limit: usize,
) {
    push_candidate(display, false, pattern, matcher, utf32, selected, limit);
    let mut cursor = display;
    while let Some((parent, _)) = cursor.rsplit_once('/') {
        if seen_dirs.contains(parent) {
            break;
        }
        seen_dirs.insert(parent.to_owned());
        push_candidate(parent, true, pattern, matcher, utf32, selected, limit);
        cursor = parent;
    }
}

fn scan_walk(
    root: &Path,
    pattern: &Pattern,
    matcher: &mut Matcher,
    utf32: &mut Vec<char>,
    selected: &mut BinaryHeap<Ranked>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    std::fs::metadata(root)?;
    let mut walk = WalkBuilder::new(root);
    walk.require_git(false)
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
    for (count, entry) in walk.build().enumerate() {
        if count.is_multiple_of(256) {
            check(cancel)?;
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
        push_candidate(
            display,
            kind.is_dir(),
            pattern,
            matcher,
            utf32,
            selected,
            limit,
        );
    }
    Ok(())
}
