//! Debounced filesystem invalidation for a checkout and its Git metadata.

use std::{
    collections::HashSet,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::{
    io::AsyncWriteExt as _,
    sync::mpsc::{self, error::TrySendError},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    BoundedRead, Error, Identity, Repository, bytes_path, command, failure, read_bounded, run,
};

/// Receives coalesced status invalidations while the watcher is alive.
#[derive(Debug)]
pub struct StatusWatch {
    changes: mpsc::Receiver<Result<(), Error>>,
}

impl StatusWatch {
    /// Wait for the next coalesced change.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] when `cancel` fires.
    pub async fn changed(&mut self, cancel: &CancellationToken) -> Result<(), Error> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::Cancelled),
            change = self.changes.recv() => change.unwrap_or_else(|| {
                Err(notify::Error::generic("status watch owner exited").into())
            }),
        }
    }
}

impl Repository {
    /// Watch the checkout and Git metadata, coalescing events for `debounce`.
    ///
    /// # Errors
    /// Returns an error if the filesystem watcher cannot be created.
    pub async fn watch(
        &self,
        debounce: Duration,
        cancel: &CancellationToken,
    ) -> Result<StatusWatch, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let target = Target {
            identity: self.identity().clone(),
            submodules: self.submodules(cancel).await?,
        };
        let specs = target.paths(cancel).await?;
        let initial_paths = specs.iter().map(|spec| spec.path.clone()).collect();
        let overflow = Arc::new(AtomicBool::new(false));
        let callback_overflow = Arc::clone(&overflow);
        let (watcher, events) = tokio::task::spawn_blocking(move || {
            let (callback, events) = mpsc::channel(EVENT_QUEUE);
            let mut watcher =
                notify::recommended_watcher(move |event| match callback.try_send(event) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        callback_overflow.store(true, Ordering::Release);
                    }
                    Err(TrySendError::Closed(_)) => {
                        tracing::debug!("status watch receiver closed");
                    }
                })?;
            for spec in specs {
                watcher.watch(&spec.path, spec.mode)?;
            }
            Ok::<_, Error>((watcher, events))
        })
        .await??;
        let (changes, receiver) = mpsc::channel(1);
        let state = WatchState {
            watcher,
            watched: initial_paths,
            target,
            changes,
        };
        tokio::spawn(state.drive(events, debounce, overflow));
        Ok(StatusWatch { changes: receiver })
    }
}

#[derive(Debug)]
struct Target {
    identity: Identity,
    submodules: Vec<PathBuf>,
}

impl Repository {
    async fn submodules(&self, cancel: &CancellationToken) -> Result<Vec<PathBuf>, Error> {
        if self.identity().checkout.is_none() {
            return Ok(Vec::new());
        }
        let mut git = command(self.open_path());
        git.args(["ls-files", "--stage", "-z"]);
        let output = run(git, cancel).await?;
        Ok(parse_submodules(&output))
    }
}

fn parse_submodules(output: &[u8]) -> Vec<PathBuf> {
    output
        .split(|byte| *byte == b'\0')
        .filter_map(|record| {
            let mut fields = record.splitn(2, |byte| *byte == b'\t');
            let meta = fields.next()?;
            let path = fields.next()?;
            meta.starts_with(b"160000 ").then(|| bytes_path(path))
        })
        .collect()
}

const EVENT_QUEUE: usize = 256;

#[derive(Debug)]
struct WatchSpec {
    path: PathBuf,
    mode: RecursiveMode,
}

impl Target {
    async fn paths(&self, cancel: &CancellationToken) -> Result<Vec<WatchSpec>, Error> {
        let mut paths = self.identity.metadata_paths();
        if let Some(checkout) = &self.identity.checkout {
            paths.extend(checkout_paths(checkout, cancel).await?);
        }
        let mut seen = HashSet::new();
        paths.retain(|spec| seen.insert(spec.path.clone()));
        Ok(paths)
    }
}

impl Identity {
    fn metadata_paths(&self) -> Vec<WatchSpec> {
        let mut paths = vec![WatchSpec {
            path: self.common_dir.clone(),
            mode: RecursiveMode::NonRecursive,
        }];
        let refs = self.common_dir.join("refs");
        if refs.is_dir() {
            paths.push(WatchSpec {
                path: refs,
                mode: RecursiveMode::Recursive,
            });
        }
        let info = self.common_dir.join("info");
        if info.is_dir() {
            paths.push(WatchSpec {
                path: info,
                mode: RecursiveMode::NonRecursive,
            });
        }
        let worktrees = self.common_dir.join("worktrees");
        if worktrees.is_dir() {
            paths.push(WatchSpec {
                path: worktrees.clone(),
                mode: RecursiveMode::Recursive,
            });
        }
        if self.git_dir != self.common_dir && !self.git_dir.starts_with(&worktrees) {
            paths.push(WatchSpec {
                path: self.git_dir.clone(),
                mode: RecursiveMode::NonRecursive,
            });
        }
        paths
    }
}

async fn checkout_paths(root: &Path, cancel: &CancellationToken) -> Result<Vec<WatchSpec>, Error> {
    let mut paths = vec![WatchSpec {
        path: root.to_path_buf(),
        mode: RecursiveMode::NonRecursive,
    }];
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut entries = tokio::fs::read_dir(&directory).await?;
        let mut children = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir() && entry.file_name() != OsStr::new(".git") {
                children.push(entry.path());
            }
        }
        let relative = children
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok().map(Path::to_path_buf))
            .collect::<HashSet<_>>();
        let ignored = if relative.is_empty() {
            HashSet::new()
        } else {
            ignored_paths(root, &relative).await?
        };
        for child in children {
            let Ok(relative) = child.strip_prefix(root) else {
                continue;
            };
            if ignored.contains(relative) {
                continue;
            }
            pending.push(child.clone());
            paths.push(WatchSpec {
                path: child,
                mode: RecursiveMode::NonRecursive,
            });
        }
    }
    Ok(paths)
}

#[derive(Debug)]
enum Relevance {
    Worktree,
    Metadata,
    Ignore,
}

impl Target {
    fn classify(&self, path: &Path) -> Relevance {
        let identity = &self.identity;
        if let Ok(relative) = path.strip_prefix(&identity.git_dir) {
            return metadata(relative);
        }
        if let Ok(relative) = path.strip_prefix(&identity.common_dir) {
            return metadata(relative);
        }
        if let Some(checkout) = &identity.checkout
            && let Ok(relative) = path.strip_prefix(checkout)
        {
            if let Ok(relative) = relative.strip_prefix(".git") {
                return metadata(relative);
            }
            if let Some(relative) = nested_git(relative) {
                return if relative.as_os_str().is_empty() {
                    Relevance::Ignore
                } else {
                    metadata(relative)
                };
            }
            if self
                .submodules
                .iter()
                .any(|submodule| relative.starts_with(submodule))
            {
                return Relevance::Metadata;
            }
        }
        Relevance::Worktree
    }
}

fn nested_git(path: &Path) -> Option<&Path> {
    let mut components = path.components();
    while let Some(component) = components.next() {
        if component.as_os_str() == OsStr::new(".git") {
            return Some(components.as_path());
        }
    }
    None
}

fn metadata(path: &Path) -> Relevance {
    if path.extension() == Some(OsStr::new("lock")) {
        return Relevance::Ignore;
    }
    if path == Path::new("HEAD")
        || path == Path::new("index")
        || path == Path::new("packed-refs")
        || path == Path::new("info/exclude")
        || path == Path::new("config")
        || path == Path::new("config.worktree")
        || path.starts_with("refs")
    {
        return Relevance::Metadata;
    }
    let Ok(rest) = path.strip_prefix("worktrees") else {
        return Relevance::Ignore;
    };
    let mut components = rest.components();
    let Some(_name) = components.next() else {
        return Relevance::Ignore;
    };
    let Some(file) = components.next() else {
        return Relevance::Ignore;
    };
    if components.next().is_none()
        && (file.as_os_str() == OsStr::new("HEAD")
            || file.as_os_str() == OsStr::new("index")
            || file.as_os_str() == OsStr::new("config.worktree"))
    {
        Relevance::Metadata
    } else {
        Relevance::Ignore
    }
}

const MAX_IGNORE_PATHS: usize = 256;
const MAX_IGNORE_BYTES: usize = 1024 * 1024;

struct WatchState {
    watcher: RecommendedWatcher,
    watched: HashSet<PathBuf>,
    target: Target,
    changes: mpsc::Sender<Result<(), Error>>,
}

#[derive(Debug, Default)]
struct Batch {
    paths: HashSet<PathBuf>,
    wake: bool,
    error: Option<Error>,
}

impl Batch {
    fn add(&mut self, event: notify::Result<Event>, target: &Target) {
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                self.error = Some(Error::Watch(error));
                return;
            }
        };
        if matches!(&event.kind, EventKind::Access(_)) {
            return;
        }
        if event.paths.is_empty() {
            self.wake = true;
            return;
        }
        for path in event.paths {
            match target.classify(&path) {
                Relevance::Metadata => self.wake = true,
                Relevance::Worktree => {
                    if self.paths.contains(&path) {
                        continue;
                    }
                    if self.paths.len() >= MAX_IGNORE_PATHS {
                        self.wake = true;
                    } else {
                        self.paths.insert(path);
                    }
                }
                Relevance::Ignore => {}
            }
        }
    }

    async fn send(self, state: &mut WatchState) {
        if let Some(error) = self.error {
            send(&state.changes, Err(error));
            return;
        }
        if self.paths.is_empty() {
            if self.wake {
                send(&state.changes, Ok(()));
            }
            return;
        }
        let ignored = match &state.target.identity.checkout {
            Some(root) => {
                let checked = tokio::select! {
                    biased;
                    () = state.changes.closed() => return,
                    checked = ignored_paths(root, &self.paths) => checked,
                };
                match checked {
                    Ok(ignored) => ignored,
                    Err(error) => {
                        send(&state.changes, Err(error));
                        return;
                    }
                }
            }
            None => HashSet::new(),
        };
        state.watch_new_directories(&self.paths, &ignored).await;
        if self.wake || self.paths.iter().any(|path| !ignored.contains(path)) {
            send(&state.changes, Ok(()));
        }
    }
}

impl WatchState {
    /// Debounces filesystem events and reports changes until the receiver
    /// closes.
    async fn drive(
        mut self,
        mut events: mpsc::Receiver<notify::Result<Event>>,
        debounce: Duration,
        overflow: Arc<AtomicBool>,
    ) {
        loop {
            if self.changes.is_closed() {
                return;
            }
            if overflow.swap(false, Ordering::AcqRel) {
                send(&self.changes, Ok(()));
            }
            let first = tokio::select! {
                biased;
                () = self.changes.closed() => return,
                event = events.recv() => event,
            };
            let Some(first) = first else {
                return;
            };
            let started = Instant::now();
            let mut last = started;
            let mut batch = Batch::default();
            batch.add(first, &self.target);
            loop {
                let deadline = (started + debounce.saturating_mul(4)).min(last + debounce);
                tokio::select! {
                    biased;
                    () = self.changes.closed() => return,
                    () = tokio::time::sleep_until(deadline) => break,
                    event = events.recv() => {
                        let Some(event) = event else {
                            return;
                        };
                        last = Instant::now();
                        batch.add(event, &self.target);
                    }
                }
            }
            if overflow.swap(false, Ordering::AcqRel) {
                batch.wake = true;
            }
            batch.send(&mut self).await;
        }
    }

    async fn watch_new_directories(
        &mut self,
        paths: &HashSet<PathBuf>,
        ignored: &HashSet<PathBuf>,
    ) {
        for path in paths {
            if ignored.contains(path) || self.watched.contains(path) {
                continue;
            }
            let Ok(metadata) = tokio::fs::symlink_metadata(path).await else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            let cancel = CancellationToken::new();
            let specs = match checkout_paths(path, &cancel).await {
                Ok(specs) => specs,
                Err(error) => {
                    tracing::debug!(%error, path = %path.display(), "failed to scan new directory");
                    continue;
                }
            };
            for spec in specs {
                if self.watched.contains(&spec.path) {
                    continue;
                }
                if let Err(error) = self.watcher.watch(&spec.path, spec.mode) {
                    tracing::debug!(%error, path = %spec.path.display(), "failed to watch new directory");
                } else {
                    self.watched.insert(spec.path);
                }
            }
        }
    }
}

fn send(changes: &mpsc::Sender<Result<(), Error>>, message: Result<(), Error>) {
    match changes.try_send(message) {
        Ok(()) | Err(TrySendError::Closed(_)) => {}
        Err(TrySendError::Full(_)) => {
            tracing::debug!("status wakeup already pending");
        }
    }
}

async fn ignored_paths(root: &Path, paths: &HashSet<PathBuf>) -> Result<HashSet<PathBuf>, Error> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut git = command(root);
    git.args(["check-ignore", "--stdin", "-z"])
        .stdin(Stdio::piped());
    let mut child = git.spawn()?;
    let mut stdin = child.stdin.take().ok_or(Error::Invalid("git stdin pipe"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or(Error::Invalid("git stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(Error::Invalid("git stderr pipe"))?;
    let write = async move {
        for path in paths {
            stdin.write_all(path.as_os_str().as_bytes()).await?;
            stdin.write_all(&[0]).await?;
        }
        stdin.shutdown().await
    };
    let (write, stdout, stderr, status) = tokio::join!(
        write,
        read_bounded(stdout, MAX_IGNORE_BYTES),
        read_bounded(stderr, crate::MAX_ERROR_CHARS * 4),
        child.wait(),
    );
    let status = status?;
    let BoundedRead {
        bytes: stdout,
        truncated,
    } = stdout?;
    let BoundedRead { bytes: stderr, .. } = stderr?;
    match write {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(error) => return Err(error.into()),
    }
    if truncated {
        return Ok(HashSet::new());
    }
    match status.code() {
        Some(0) => Ok(stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(bytes_path)
            .collect()),
        Some(1) => Ok(HashSet::new()),
        Some(128) if String::from_utf8_lossy(&stderr).contains("is in submodule") => {
            Ok(HashSet::new())
        }
        _ => Err(failure(&git, &stderr)),
    }
}

