//! Transient ownership of a path while a database row does not yet, or no
//! longer, protects it.
//!
//! A checkout can be bound by a launch, rebound by a move, or removed; a
//! scratch directory can be adopted by a launch or a project while the sweeper
//! is looking at it; a blob's canonical file can be published by an upload
//! while the collector is unlinking it. Those operations release the SQLite
//! writer before their filesystem work finishes, so they hold a transient
//! reservation instead. One task owns the reserved set and the callers queued
//! on each path; a [`Reservation`] releases its path when dropped, which covers
//! every early return and failure, and hands it to the next queued caller.

#[cfg(feature = "test-util")]
use std::path::Path;
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    path::PathBuf,
};

use tokio::sync::{mpsc, oneshot};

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

/// What an acquisition does while another operation holds its path.
#[derive(Debug, Clone, Copy)]
enum Contention {
    /// Report [`ReservationError::Busy`] at once.
    Fail,
    /// Queue behind the holder and any earlier waiters.
    Wait,
}

type Reply = oneshot::Sender<Result<Reservation, ReservationError>>;

#[derive(Debug)]
enum Message {
    Acquire {
        path: PathBuf,
        contention: Contention,
        reply: Reply,
    },
    Release(PathBuf),
    /// Holds the next grant of a path until [`Message::Open`].
    #[cfg(feature = "test-util")]
    Gate {
        path: PathBuf,
        events: mpsc::UnboundedSender<Gated>,
    },
    #[cfg(feature = "test-util")]
    Open(PathBuf),
}

impl Reservations {
    /// Creates the handle and the task that owns the reserved set. The task
    /// ends once every handle and reservation is dropped.
    pub(super) fn new() -> (Self, impl Future<Output = ()> + Send + use<>) {
        let (sender, inbox) = mpsc::unbounded_channel();
        let owner = Self::own(sender.downgrade(), inbox);
        (Self(sender), owner)
    }

    /// Reserves `path`, or reports that another operation already holds it.
    pub(crate) async fn try_acquire(&self, path: PathBuf) -> Result<Reservation, ReservationError> {
        self.request(path, Contention::Fail).await
    }

    /// Reserves `path`, waiting for every earlier holder to release it.
    pub(crate) async fn acquire(&self, path: PathBuf) -> Result<Reservation, ReservationError> {
        self.request(path, Contention::Wait).await
    }

    /// Gates `path`: its next grant is held until [`Gate::open`].
    #[cfg(feature = "test-util")]
    pub(crate) fn gate(&self, path: PathBuf) -> Gate {
        let (events, receiver) = mpsc::unbounded_channel();
        self.0
            .send(Message::Gate {
                path: path.clone(),
                events,
            })
            .expect("the reservation owner is running");
        Gate {
            path,
            reservations: self.0.clone(),
            events: receiver,
        }
    }

    async fn request(
        &self,
        path: PathBuf,
        contention: Contention,
    ) -> Result<Reservation, ReservationError> {
        let (reply, acquired) = oneshot::channel();
        self.0
            .send(Message::Acquire {
                path,
                contention,
                reply,
            })
            .map_err(|error| {
                tracing::debug!(%error, "requesting a path reservation");
                ReservationError::Closed
            })?;
        acquired.await.map_err(|error| {
            tracing::debug!(%error, "the path reservation owner stopped");
            ReservationError::Closed
        })?
    }

    async fn own(
        reservations: mpsc::WeakUnboundedSender<Message>,
        mut inbox: mpsc::UnboundedReceiver<Message>,
    ) {
        let mut owner = Owner {
            reservations,
            held: HashMap::new(),
            #[cfg(feature = "test-util")]
            gates: HashMap::new(),
        };
        while let Some(message) = inbox.recv().await {
            match message {
                Message::Acquire {
                    path,
                    contention,
                    reply,
                } => owner.acquire(path, contention, reply),
                Message::Release(path) => owner.release(path),
                #[cfg(feature = "test-util")]
                Message::Gate { path, events } => owner.gate(path, events),
                #[cfg(feature = "test-util")]
                Message::Open(path) => owner.open(&path),
            }
        }
    }
}

/// The reserved paths and the callers queued on each.
///
/// A grant whose caller stopped waiting is dropped, and its drop releases the
/// path again, so the next waiter is served by that release.
struct Owner {
    reservations: mpsc::WeakUnboundedSender<Message>,
    held: HashMap<PathBuf, VecDeque<Reply>>,
    #[cfg(feature = "test-util")]
    gates: HashMap<PathBuf, GateState>,
}

impl Owner {
    fn acquire(&mut self, path: PathBuf, contention: Contention, reply: Reply) {
        let Some(waiters) = self.held.get_mut(&path) else {
            self.held.insert(path.clone(), VecDeque::new());
            #[cfg(feature = "test-util")]
            let Some(reply) = self.hold_at_gate(&path, reply) else {
                return;
            };
            self.grant(path, reply);
            return;
        };
        match contention {
            Contention::Wait => {
                waiters.push_back(reply);
                #[cfg(feature = "test-util")]
                self.report(&path, Gated::Queued);
            }
            Contention::Fail => {
                if reply.send(Err(ReservationError::Busy(path))).is_err() {
                    tracing::debug!("the path reservation caller stopped waiting");
                }
            }
        }
    }

    fn release(&mut self, path: PathBuf) {
        match self.held.get_mut(&path).and_then(VecDeque::pop_front) {
            Some(reply) => self.grant(path, reply),
            None => {
                self.held.remove(&path);
            }
        }
    }

    fn grant(&self, path: PathBuf, reply: Reply) {
        let Some(reservations) = self.reservations.upgrade() else {
            if reply.send(Err(ReservationError::Closed)).is_err() {
                tracing::debug!("the path reservation caller stopped waiting");
            }
            return;
        };
        if reply.send(Ok(Reservation { path, reservations })).is_err() {
            tracing::debug!("the path reservation caller stopped waiting");
        }
    }
}

/// A test synchronization gate: the next grant of its path is held so the
/// path counts as reserved while its new holder has not resumed.
#[cfg(feature = "test-util")]
struct GateState {
    events: mpsc::UnboundedSender<Gated>,
    held: Option<Reply>,
}

/// What happened at a gated path.
#[cfg(feature = "test-util")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gated {
    /// A caller was granted the path and is held at the gate.
    Granted,
    /// A caller queued behind the current holder.
    Queued,
}

/// A handle on a gated path; see [`Reservations::gate`].
#[cfg(feature = "test-util")]
pub struct Gate {
    path: PathBuf,
    reservations: mpsc::UnboundedSender<Message>,
    events: mpsc::UnboundedReceiver<Gated>,
}

#[cfg(feature = "test-util")]
impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gate")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "test-util")]
impl Gate {
    /// The next event at the gated path.
    ///
    /// # Panics
    ///
    /// Panics if the reservation owner stopped and dropped the gate's sender.
    pub async fn next(&mut self) -> Gated {
        self.events.recv().await.expect("the gate is installed")
    }

    /// Releases the held grant, if any, and removes the gate.
    ///
    /// # Panics
    ///
    /// Panics if the reservation owner already stopped.
    pub fn open(self) {
        self.reservations
            .send(Message::Open(self.path))
            .expect("the reservation owner is running");
    }
}

#[cfg(feature = "test-util")]
impl Owner {
    fn gate(&mut self, path: PathBuf, events: mpsc::UnboundedSender<Gated>) {
        self.gates.insert(path, GateState { events, held: None });
    }

    fn open(&mut self, path: &Path) {
        if let Some(GateState {
            held: Some(reply), ..
        }) = self.gates.remove(path)
        {
            self.grant(path.to_owned(), reply);
        }
    }

    /// Keeps a fresh grant of a gated path at the gate, or hands it back.
    fn hold_at_gate(&mut self, path: &Path, reply: Reply) -> Option<Reply> {
        match self.gates.get_mut(path) {
            Some(gate) if gate.held.is_none() => {
                gate.held = Some(reply);
                self.report(path, Gated::Granted);
                None
            }
            Some(_) | None => Some(reply),
        }
    }

    fn report(&self, path: &Path, event: Gated) {
        if let Some(gate) = self.gates.get(path)
            && gate.events.send(event).is_err()
        {
            tracing::debug!("the gate's test stopped watching");
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        drop(self.reservations.send(Message::Release(self.path.clone())));
    }
}
