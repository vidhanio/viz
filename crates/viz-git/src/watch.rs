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

use crate::{Error, Identity, Repository, command, failure};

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
        let identity = self.identity().clone();
        let watched_identity = identity.clone();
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
        tokio::spawn(change_loop(watcher, events, changes, debounce, identity));
        Ok(StatusWatch { changes: receiver })
    }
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

fn classify(path: &Path, identity: &Identity) -> Relevance {
    if let Ok(relative) = path.strip_prefix(&identity.git_dir) {
        return metadata(relative);
    }
    if let Ok(relative) = path.strip_prefix(&identity.common_dir) {
        return metadata(relative);
    }
    if let Some(checkout) = &identity.checkout
        && let Ok(relative) = path.strip_prefix(checkout)
        && let Ok(relative) = relative.strip_prefix(".git")
    {
        return metadata(relative);
    }
    Relevance::Worktree
}

fn metadata(path: &Path) -> Relevance {
    if path == Path::new("HEAD")
        || path == Path::new("index")
        || path == Path::new("packed-refs")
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
        && (file.as_os_str() == OsStr::new("HEAD") || file.as_os_str() == OsStr::new("index"))
    {
        Relevance::Metadata
    } else {
        Relevance::Ignore
    }
}

#[derive(Debug, Default)]
struct Batch {
    paths: HashSet<PathBuf>,
    wake: bool,
    error: Option<Error>,
}

impl Batch {
    fn add(&mut self, event: notify::Result<Event>, identity: &Identity) {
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
            match classify(&path, identity) {
                Relevance::Metadata => self.wake = true,
                Relevance::Worktree => {
                    self.paths.insert(path);
                }
                Relevance::Ignore => {}
            }
        }
    }

    async fn send(self, identity: &Identity, changes: &mpsc::Sender<Result<(), Error>>) {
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
        let ignored = match &identity.checkout {
            Some(root) => match ignored_paths(root, &self.paths).await {
                Ok(ignored) => ignored,
                Err(error) => {
                    send(changes, Err(error));
                    return;
                }
            },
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
    if let Some(mut stdin) = child.stdin.take() {
        for path in paths {
            stdin.write_all(path.as_os_str().as_bytes()).await?;
            stdin.write_all(&[0]).await?;
        }
    }
    let output = child.wait_with_output().await?;
    match output.status.code() {
        Some(0) => Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(crate::bytes_path)
            .collect()),
        Some(1) => Ok(HashSet::new()),
        _ => Err(failure(&git, &output.stderr)),
    }
}

async fn change_loop(
    _watcher: RecommendedWatcher,
    mut events: mpsc::UnboundedReceiver<notify::Result<Event>>,
    changes: mpsc::Sender<Result<(), Error>>,
    debounce: Duration,
    identity: Identity,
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
        batch.add(first, &identity);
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
                    batch.add(event, &identity);
                }
            }
        }
        batch.send(&identity, &changes).await;
    }
}
