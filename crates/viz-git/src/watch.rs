//! Debounced filesystem invalidation for a checkout and its Git metadata.

use std::{path::PathBuf, time::Duration};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{Error, Identity, Repository};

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

pub async fn watch(
    repo: &Repository,
    debounce: Duration,
    cancel: &CancellationToken,
) -> Result<StatusWatch, Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let identity = repo.identity().clone();
    let (watcher, events) = tokio::task::spawn_blocking(move || {
        let (callback, events) = mpsc::unbounded_channel();
        let mut watcher = notify::recommended_watcher(move |event| {
            if callback.send(event).is_err() {
                tracing::debug!("status watch receiver closed");
            }
        })?;
        for root in roots(&identity) {
            watcher.watch(&root, RecursiveMode::Recursive)?;
        }
        Ok::<_, Error>((watcher, events))
    })
    .await??;
    let (changes, receiver) = mpsc::channel(1);
    tokio::spawn(change_loop(watcher, events, changes, debounce));
    Ok(StatusWatch { changes: receiver })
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

async fn change_loop(
    _watcher: RecommendedWatcher,
    mut events: mpsc::UnboundedReceiver<notify::Result<notify::Event>>,
    changes: mpsc::Sender<Result<(), Error>>,
    debounce: Duration,
) {
    loop {
        let Some(event) = events.recv().await else {
            return;
        };
        let started = Instant::now();
        let mut last = started;
        let mut error = event.err();
        loop {
            let deadline = (started + debounce.saturating_mul(4)).min(last + debounce);
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                event = events.recv() => {
                    let Some(event) = event else {
                        return;
                    };
                    last = Instant::now();
                    error = error.or_else(|| event.err());
                }
            }
        }
        let message = error.map_or_else(|| Ok(()), |error| Err(Error::Watch(error)));
        if changes.send(message).await.is_err() {
            return;
        }
    }
}
