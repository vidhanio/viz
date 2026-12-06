//! Debounced filesystem invalidation for a checkout and its Git metadata.

use std::{
    collections::HashSet,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::{
    io::AsyncWriteExt as _,
    sync::mpsc::{self, error::TrySendError},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{Error, Identity, Repository, bytes_path, command, failure, read_bounded, run};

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
            submodules: submodules(self, cancel).await?,
        };
        let watched_identity = target.identity.clone();
        let (watcher, events) = tokio::task::spawn_blocking(move || {
            let (callback, events) = mpsc::unbounded_channel();
            let mut watcher = notify::recommended_watcher(move |event| {
                if callback.send(event).is_err() {
                    tracing::debug!("status watch receiver closed");
                }
            })?;
            for root in roots(&watched_identity) {
                watcher.watch(&root, RecursiveMode::Recursive)?;
            }
            Ok::<_, Error>((watcher, events))
        })
        .await??;
        let (changes, receiver) = mpsc::channel(1);
        tokio::spawn(change_loop(watcher, events, changes, debounce, target));
        Ok(StatusWatch { changes: receiver })
    }
}

#[derive(Debug)]
struct Target {
    identity: Identity,
    submodules: Vec<PathBuf>,
}

async fn submodules(repo: &Repository, cancel: &CancellationToken) -> Result<Vec<PathBuf>, Error> {
    if repo.identity().checkout.is_none() {
        return Ok(Vec::new());
    }
    let mut git = command(repo.open_path());
    git.args(["ls-files", "--stage", "-z"]);
    let output = run(git, cancel).await?;
    Ok(parse_submodules(&output))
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

/// Watch the checkout, or the metadata directory for a bare repository. A
/// linked worktree needs both.
fn roots(identity: &Identity) -> Vec<PathBuf> {
    match &identity.checkout {
        Some(checkout) if identity.common_dir.starts_with(checkout) => vec![checkout.clone()],
        Some(checkout) => vec![identity.common_dir.clone(), checkout.clone()],
        None => vec![identity.common_dir.clone()],
    }
}

#[derive(Debug)]
enum Relevance {
    Worktree,
    Metadata,
    Ignore,
}

fn classify(path: &Path, target: &Target) -> Relevance {
    let identity = &target.identity;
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
        if target
            .submodules
            .iter()
            .any(|submodule| path.starts_with(submodule))
        {
            return Relevance::Metadata;
        }
    }
    Relevance::Worktree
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
            match classify(&path, target) {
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

    async fn send(self, target: &Target, changes: &mpsc::Sender<Result<(), Error>>) {
        if let Some(error) = self.error {
            send(changes, Err(error));
            return;
        }
        if self.paths.is_empty() {
            if self.wake {
                send(changes, Ok(()));
            }
            return;
        }
        let ignored = match &target.identity.checkout {
            Some(root) => {
                let checked = tokio::select! {
                    biased;
                    () = changes.closed() => return,
                    checked = ignored_paths(root, &self.paths) => checked,
                };
                match checked {
                    Ok(ignored) => ignored,
                    Err(error) => {
                        send(changes, Err(error));
                        return;
                    }
                }
            }
            None => HashSet::new(),
        };
        if self.wake || self.paths.iter().any(|path| !ignored.contains(path)) {
            send(changes, Ok(()));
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
    let read_stdout = async move { read_bounded(stdout, MAX_IGNORE_BYTES).await };
    let read_stderr = async move {
        let (stderr, _) = read_bounded(stderr, crate::MAX_ERROR_CHARS * 4).await?;
        Ok::<_, std::io::Error>(stderr)
    };
    let ((), (stdout, truncated), stderr, status) =
        tokio::try_join!(write, read_stdout, read_stderr, child.wait())?;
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

async fn change_loop(
    _watcher: RecommendedWatcher,
    mut events: mpsc::UnboundedReceiver<notify::Result<Event>>,
    changes: mpsc::Sender<Result<(), Error>>,
    debounce: Duration,
    target: Target,
) {
    loop {
        if changes.is_closed() {
            return;
        }
        let first = tokio::select! {
            biased;
            () = changes.closed() => return,
            event = events.recv() => event,
        };
        let Some(first) = first else {
            return;
        };
        let started = Instant::now();
        let mut last = started;
        let mut batch = Batch::default();
        batch.add(first, &target);
        loop {
            let deadline = (started + debounce.saturating_mul(4)).min(last + debounce);
            tokio::select! {
                biased;
                () = changes.closed() => return,
                () = tokio::time::sleep_until(deadline) => break,
                event = events.recv() => {
                    let Some(event) = event else {
                        return;
                    };
                    last = Instant::now();
                    batch.add(event, &target);
                }
            }
        }
        batch.send(&target, &changes).await;
    }
}
