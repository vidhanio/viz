//! Transient ownership of a path while a database row does not yet, or no
//! longer, protects it.
//!
//! A checkout can be bound by a launch, rebound by a move, or removed; a
//! scratch directory can be created by a launch while the sweeper is looking
//! at it. Those operations release the SQLite writer before their filesystem
//! work finishes, so they hold a transient reservation instead. One task owns
//! the reserved set; a [`Reservation`] releases its path when dropped, which
//! covers every early return and failure.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use tokio::sync::{mpsc, oneshot};

use super::Workspace;

/// Why a path could not be reserved.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReservationError {
    #[error("{0} is being changed")]
    Busy(PathBuf),
    #[error("path reservations stopped")]
    Closed,
}

/// The handle used to take transient path reservations.
#[derive(Debug, Clone)]
pub(crate) struct Reservations(mpsc::UnboundedSender<Message>);

/// A path held for the lifetime of this guard.
#[derive(Debug)]
pub(crate) struct Reservation {
    path: PathBuf,
    reservations: mpsc::UnboundedSender<Message>,
}

pub(super) enum Message {
    Acquire {
        path: PathBuf,
        reply: oneshot::Sender<Result<Reservation, ReservationError>>,
    },
    Release(PathBuf),
}

impl Reservations {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<Message>) {
        let (sender, inbox) = mpsc::unbounded_channel();
        (Self(sender), inbox)
    }

    /// Reserves `path`, or reports that another operation already holds it.
    pub(crate) async fn acquire(&self, path: PathBuf) -> Result<Reservation, ReservationError> {
        let (reply, acquired) = oneshot::channel();
        self.0
            .send(Message::Acquire {
                path: path.clone(),
                reply,
            })
            .map_err(|error| {
                tracing::debug!(%error, "requesting a path reservation");
                ReservationError::Closed
            })?;
        match acquired.await {
            Ok(Ok(reservation)) => Ok(reservation),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(ReservationError::Closed),
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        drop(self.reservations.send(Message::Release(self.path.clone())));
    }
}

impl Workspace {
    /// Owns the reserved-path set for the workspace's lifetime.
    pub(super) async fn keep_reservations(
        self: Arc<Self>,
        mut inbox: mpsc::UnboundedReceiver<Message>,
    ) {
        let mut held = HashSet::new();
        loop {
            tokio::select! {
                () = self.closing.cancelled() => return,
                message = inbox.recv() => {
                    let Some(message) = message else {
                        return;
                    };
                    match message {
                        Message::Acquire { path, reply } => {
                            if held.insert(path.clone()) {
                                let reservation = Reservation {
                                    path,
                                    reservations: self.reservations.0.clone(),
                                };
                                if reply.send(Ok(reservation)).is_err() {
                                    tracing::debug!(
                                        "the path reservation caller stopped waiting"
                                    );
                                }
                            } else if reply.send(Err(ReservationError::Busy(path))).is_err() {
                                tracing::debug!("the path reservation caller stopped waiting");
                            }
                        }
                        Message::Release(path) => {
                            held.remove(&path);
                        }
                    }
                }
            }
        }
    }
}
