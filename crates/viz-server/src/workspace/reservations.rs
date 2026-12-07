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
    #[cfg(test)]
    Gate {
        path: PathBuf,
        events: mpsc::UnboundedSender<Gated>,
    },
    #[cfg(test)]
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
            #[cfg(test)]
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
                #[cfg(test)]
                Message::Gate { path, events } => owner.gate(path, events),
                #[cfg(test)]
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
    #[cfg(test)]
    gates: HashMap<PathBuf, GateState>,
}

impl Owner {
    fn acquire(&mut self, path: PathBuf, contention: Contention, reply: Reply) {
        let Some(waiters) = self.held.get_mut(&path) else {
            self.held.insert(path.clone(), VecDeque::new());
            #[cfg(test)]
            let Some(reply) = self.hold_at_gate(&path, reply) else {
                return;
            };
            self.grant(path, reply);
            return;
        };
        match contention {
            Contention::Wait => {
                waiters.push_back(reply);
                #[cfg(test)]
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

/// A test gate: the next grant of its path is held back, so the path counts
/// as reserved while its new holder has not yet resumed.
#[cfg(test)]
struct GateState {
    events: mpsc::UnboundedSender<Gated>,
    held: Option<Reply>,
}

/// What happened at a gated path.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gated {
    /// A caller was granted the path and is held at the gate.
    Granted,
    /// A caller queued behind the current holder.
    Queued,
}

/// A handle on a gated path; see [`Reservations::gate`].
#[cfg(test)]
pub(crate) struct Gate {
    path: PathBuf,
    reservations: mpsc::UnboundedSender<Message>,
    events: mpsc::UnboundedReceiver<Gated>,
}

#[cfg(test)]
impl Reservations {
    /// Gates `path`: its next grant is held until [`Gate::open`], and the gate
    /// reports that grant and every caller that queues behind it.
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
}

#[cfg(test)]
impl Gate {
    /// The next event at the gated path.
    pub(crate) async fn next(&mut self) -> Gated {
        self.events.recv().await.expect("the gate is installed")
    }

    /// Releases the held grant, if any, and removes the gate.
    pub(crate) fn open(self) {
        self.reservations
            .send(Message::Open(self.path))
            .expect("the reservation owner is running");
    }
}

#[cfg(test)]
impl Owner {
    fn gate(&mut self, path: PathBuf, events: mpsc::UnboundedSender<Gated>) {
        self.gates.insert(path, GateState { events, held: None });
    }

    fn open(&mut self, path: &std::path::Path) {
        if let Some(GateState {
            held: Some(reply), ..
        }) = self.gates.remove(path)
        {
            self.grant(path.to_owned(), reply);
        }
    }

    /// Keeps a fresh grant of a gated path at the gate, or hands it back.
    fn hold_at_gate(&mut self, path: &std::path::Path, reply: Reply) -> Option<Reply> {
        match self.gates.get_mut(path) {
            Some(gate) if gate.held.is_none() => {
                gate.held = Some(reply);
                self.report(path, Gated::Granted);
                None
            }
            Some(_) | None => Some(reply),
        }
    }

    fn report(&self, path: &std::path::Path, event: Gated) {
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A waiting caller is served only once the holder releases, a failing
    /// caller is refused meanwhile, and a waiter that gave up does not keep
    /// the path from the next one.
    #[tokio::test]
    async fn waiters_take_over_in_order_once_the_holder_releases() {
        let (reservations, owner) = Reservations::new();
        tokio::spawn(owner);
        let path = PathBuf::from("/blobs/sha256/ab/abcd");
        let held = reservations
            .try_acquire(path.clone())
            .await
            .expect("the first reservation is granted");

        assert!(matches!(
            reservations.try_acquire(path.clone()).await,
            Err(ReservationError::Busy(_))
        ));
        let abandoned = tokio::time::timeout(
            Duration::from_millis(20),
            reservations.acquire(path.clone()),
        )
        .await;
        assert!(abandoned.is_err(), "a waiter is not served while held");

        let waiting = tokio::spawn({
            let reservations = reservations.clone();
            let path = path.clone();
            async move { reservations.acquire(path).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(held);
        let next = waiting
            .await
            .expect("the waiter joins")
            .expect("the waiter is served after release");
        assert!(matches!(
            reservations.try_acquire(path.clone()).await,
            Err(ReservationError::Busy(_))
        ));
        drop(next);
        reservations
            .try_acquire(path)
            .await
            .expect("a released path is free");
    }
}
