//! Debounced, ignore-aware invalidation for worktree and repository metadata.
//!
//! Uses a single [`RecommendedWatcher`] per checkout and registers
//! non-recursive watches on directories discovered via [`ignore::WalkBuilder`]
//! or containing indexed files, plus `.git` metadata, avoiding inotify
//! exhaustion and spurious refreshes from ignored build trees such as `target/`
//! or `node_modules/`.

use std::{
    collections::HashSet,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use gix::{bstr::ByteSlice, index::entry::Mode, worktree::stack::state::ignore::Source};
use ignore::WalkBuilder;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::{sync::Notify, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, blocking};

/// Maximum distinct checkout paths buffered between wakeups before falling back
/// to a directory rescan.
const MAX_PENDING_PATHS: usize = 1024;

#[derive(Default)]
struct WatchState {
    metadata_dirty: bool,
    rescan_dirs: bool,
    rescan_refs: bool,
    error: Option<notify::Error>,
    checkout_paths: HashSet<PathBuf>,
}

struct WatchInbox {
    state: Mutex<WatchState>,
    wake: Notify,
}

impl WatchInbox {
    fn push(&self, event: Result<notify::Event, notify::Error>, metadata: &[PathBuf; 2]) {
        let mut state = self.state.lock().expect("status watch state poisoned");
        let mut notify_now = false;
        match event {
            Err(error) => {
                state.error.get_or_insert(error);
                notify_now = true;
            }
            Ok(event) => {
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                if event.need_rescan() || event.paths.is_empty() {
                    state.metadata_dirty = true;
                    state.rescan_dirs = true;
                    state.rescan_refs = true;
                    notify_now = true;
                } else {
                    for path in event.paths {
                        if let Some(rel) =
                            metadata.iter().find_map(|dir| path.strip_prefix(dir).ok())
                        {
                            if affects_metadata(rel)
                                && path.extension().is_none_or(|ext| ext != "lock")
                            {
                                state.metadata_dirty = true;
                                state.rescan_dirs |= matches!(
                                    rel.to_str(),
                                    Some(
                                        "index"
                                            | "info"
                                            | "info/exclude"
                                            | "config"
                                            | "config.worktree"
                                    )
                                );
                                if rel
                                    .components()
                                    .next()
                                    .is_some_and(|c| c.as_os_str() == "refs")
                                {
                                    state.rescan_refs = true;
                                }
                                notify_now = true;
                            }
                        } else {
                            if state.checkout_paths.len() < MAX_PENDING_PATHS {
                                state.checkout_paths.insert(path);
                            } else {
                                state.metadata_dirty = true;
                                state.rescan_dirs = true;
                            }
                            notify_now = true;
                        }
                    }
                }
            }
        }
        drop(state);
        if notify_now {
            self.wake.notify_one();
        }
    }
}

struct WatchInner {
    watcher: RecommendedWatcher,
    repo: gix::Repository,
    checkout: Option<PathBuf>,
    refs_dir: PathBuf,
    watched_dirs: HashSet<PathBuf>,
    pending_relevant: bool,
}

/// Receives coalesced, ignore-filtered status invalidations while the watcher
/// is alive.
pub struct StatusWatch {
    inner: Arc<Mutex<WatchInner>>,
    inbox: Arc<WatchInbox>,
    debounce: Duration,
    /// The first and last relevant events survive a cancelled wait when the
    /// caller's select loop handles a workspace event during debounce.
    burst: Option<(Instant, Instant)>,
}

const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<StatusWatch>();
};

impl std::fmt::Debug for StatusWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let watched_dirs = self
            .inner
            .lock()
            .map_or(0, |inner| inner.watched_dirs.len());
        f.debug_struct("StatusWatch")
            .field("debounce", &self.debounce)
            .field("watched_dirs", &watched_dirs)
            .finish_non_exhaustive()
    }
}

impl Repository {
    /// Watch non-ignored checkout directories, the worktree index, and shared
    /// refs using a single watcher per checkout.
    ///
    /// # Errors
    /// Returns an error if the filesystem watcher cannot be created or
    /// registered.
    pub async fn watch(
        &self,
        debounce: Duration,
        cancel: &CancellationToken,
    ) -> Result<StatusWatch, Error> {
        let identity = self.identity().clone();
        blocking(cancel, move |_| {
            let repo = gix::open(identity.checkout.as_deref().unwrap_or(&identity.git_dir))?;
            let inbox = Arc::new(WatchInbox {
                state: Mutex::new(WatchState::default()),
                wake: Notify::new(),
            });
            let callback_inbox = Arc::clone(&inbox);
            let metadata = [identity.git_dir.clone(), identity.common_dir.clone()];
            let mut watcher = notify::recommended_watcher(move |event| {
                callback_inbox.push(event, &metadata);
            })?;

            let mut watched_dirs = HashSet::new();
            if let Some(checkout) = &identity.checkout {
                let index = repo.index_or_empty()?;
                for dir in checkout_dirs(checkout, &index)? {
                    match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                        Ok(()) => {
                            watched_dirs.insert(dir);
                        }
                        Err(error)
                            if dir != *checkout
                                && matches!(error.kind, notify::ErrorKind::PathNotFound) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            watcher.watch(&identity.git_dir, RecursiveMode::NonRecursive)?;
            if identity.common_dir != identity.git_dir {
                watcher.watch(&identity.common_dir, RecursiveMode::NonRecursive)?;
            }
            let info_dir = identity.common_dir.join("info");
            if info_dir.is_dir() {
                watcher.watch(&info_dir, RecursiveMode::NonRecursive)?;
            }
            let refs_dir = identity.common_dir.join("refs");
            if refs_dir.is_dir() {
                watcher.watch(&refs_dir, RecursiveMode::Recursive)?;
            }
            Ok(StatusWatch {
                inner: Arc::new(Mutex::new(WatchInner {
                    watcher,
                    repo,
                    checkout: identity.checkout,
                    refs_dir,
                    watched_dirs,
                    pending_relevant: false,
                })),
                inbox,
                debounce,
                burst: None,
            })
        })
        .await
    }
}

fn checkout_dirs(root: &Path, index: &gix::index::State) -> Result<HashSet<PathBuf>, Error> {
    std::fs::metadata(root)?;
    let mut dirs = HashSet::new();
    let mut walk = WalkBuilder::new(root);
    walk.hidden(false)
        .ignore(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(|entry| {
            entry.depth() == 0
                || (entry.file_type().is_some_and(|kind| kind.is_dir())
                    && entry.file_name() != ".git")
        });
    for entry in walk.build() {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            dirs.insert(entry.into_path());
        }
    }
    let mut indexed = HashSet::new();
    for entry in index.entries() {
        let path = PathBuf::from(crate::path_bytes(entry.path(index)));
        for parent in path.ancestors().skip(1) {
            let dir = root.join(parent);
            if dirs.contains(&dir) || !indexed.insert(dir) {
                break;
            }
        }
    }
    for dir in indexed {
        if dir.canonicalize().is_ok_and(|canonical| canonical == dir) && dir.is_dir() {
            dirs.insert(dir);
        }
    }
    Ok(dirs)
}

fn affects_metadata(rel: &Path) -> bool {
    matches!(
        rel.components()
            .next()
            .and_then(|part| part.as_os_str().to_str()),
        None | Some(
            "HEAD"
                | "index"
                | "refs"
                | "packed-refs"
                | "config"
                | "config.worktree"
                | "MERGE_HEAD"
                | "CHERRY_PICK_HEAD"
                | "REVERT_HEAD"
                | "rebase-merge"
                | "rebase-apply"
                | "info"
        )
    )
}

impl StatusWatch {
    /// Waits for the next coalesced status-affecting change.
    ///
    /// # Errors
    /// Returns an error if cancelled or if the underlying filesystem watcher
    /// reports an error.
    pub async fn changed(&mut self, cancel: &CancellationToken) -> Result<(), Error> {
        let inbox = Arc::clone(&self.inbox);
        loop {
            let inner = Arc::clone(&self.inner);
            let pending_inbox = Arc::clone(&self.inbox);
            blocking(cancel, move |_| {
                process_pending_locked(&inner, &pending_inbox)
            })
            .await?;
            let relevant = take_pending_relevant(&self.inner);
            if relevant {
                let now = Instant::now();
                self.burst.get_or_insert((now, now)).1 = now;
            }
            let flush = async {
                if let Some((first, last)) = self.burst {
                    let deadline =
                        (first + self.debounce.saturating_mul(4)).min(last + self.debounce);
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Error::Cancelled),
                () = flush => {
                    self.burst = None;
                    return Ok(());
                }
                () = inbox.wake.notified() => {}
            }
        }
    }
}

fn take_pending_relevant(inner: &Mutex<WatchInner>) -> bool {
    std::mem::take(
        &mut inner
            .lock()
            .expect("status watch inner poisoned")
            .pending_relevant,
    )
}

fn process_pending_locked(inner: &Mutex<WatchInner>, inbox: &WatchInbox) -> Result<(), Error> {
    inner
        .lock()
        .expect("status watch inner poisoned")
        .process_pending(inbox)
}

impl WatchInner {
    fn process_pending(&mut self, inbox: &WatchInbox) -> Result<(), Error> {
        let pending = {
            let mut state = inbox.state.lock().expect("status watch state poisoned");
            if let Some(error) = state.error.take() {
                return Err(Error::Watch(error));
            }
            std::mem::take(&mut *state)
        };
        if pending.rescan_refs && self.refs_dir.is_dir() {
            self.watcher
                .watch(&self.refs_dir, RecursiveMode::Recursive)?;
        }
        let mut relevant = pending.metadata_dirty;
        let mut rescan_dirs = pending.rescan_dirs;

        if let Some(checkout) = self.checkout.clone()
            && (rescan_dirs || !pending.checkout_paths.is_empty())
        {
            let index = self.repo.index_or_empty()?;
            for path in pending.checkout_paths {
                let Ok(rel) = path.strip_prefix(&checkout) else {
                    continue;
                };
                if rel.as_os_str().is_empty() {
                    continue;
                }
                if path.file_name() == Some(OsStr::new(".gitignore")) {
                    rescan_dirs = true;
                    relevant = true;
                    continue;
                }
                if self.is_path_ignored(&path, rel, &index)? {
                    continue;
                }
                relevant = true;
                if path.is_dir() || (!path.exists() && self.watched_dirs.contains(&path)) {
                    rescan_dirs = true;
                }
            }
            if rescan_dirs {
                self.sync_watched_dirs(&checkout, &index)?;
            }
        }

        self.pending_relevant |= relevant;
        Ok(())
    }

    /// Whether a change at `abs` (`rel` in the checkout) can't affect status:
    /// it is ignored, and neither tracked nor above anything tracked.
    fn is_path_ignored(
        &self,
        abs: &Path,
        rel: &Path,
        index: &gix::index::State,
    ) -> Result<bool, Error> {
        let missing = !abs.exists();
        let mut excludes =
            self.repo
                .excludes(index, None, Source::WorktreeThenIdMappingIfNotSkipped)?;
        let mode = if abs.is_dir() { Mode::DIR } else { Mode::FILE };
        let mut ignored = excludes.at_path(rel, Some(mode))?.is_excluded();
        // A deleted directory looks like a missing file.
        if !ignored && missing {
            ignored = excludes.at_path(rel, Some(Mode::DIR))?.is_excluded();
        }
        if !ignored || self.watched_dirs.contains(abs) {
            return Ok(false);
        }
        let Some(rel) = rel.to_str().map(|rel| rel.replace('\\', "/")) else {
            return Ok(false);
        };
        if index.entry_by_path(rel.as_bytes().as_bstr()).is_some() {
            return Ok(false);
        }
        if abs.is_dir() || missing {
            let prefix = format!("{rel}/");
            return Ok(index
                .prefixed_entries(prefix.as_bytes().as_bstr())
                .is_none_or(<[_]>::is_empty));
        }
        Ok(true)
    }

    fn sync_watched_dirs(
        &mut self,
        checkout: &Path,
        index: &gix::index::State,
    ) -> Result<(), Error> {
        let desired = checkout_dirs(checkout, index)?;
        let stale: Vec<PathBuf> = self.watched_dirs.difference(&desired).cloned().collect();
        for dir in stale {
            if let Err(error) = self.watcher.unwatch(&dir)
                && !matches!(
                    error.kind,
                    notify::ErrorKind::WatchNotFound | notify::ErrorKind::PathNotFound
                )
            {
                return Err(error.into());
            }
            self.watched_dirs.remove(&dir);
        }
        for dir in desired {
            if self.watched_dirs.insert(dir.clone())
                && let Err(error) = self.watcher.watch(&dir, RecursiveMode::NonRecursive)
            {
                self.watched_dirs.remove(&dir);
                if dir != checkout && matches!(error.kind, notify::ErrorKind::PathNotFound) {
                    continue;
                }
                return Err(error.into());
            }
        }
        Ok(())
    }
}
