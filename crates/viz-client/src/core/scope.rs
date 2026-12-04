//! Session and watch correlation for asynchronously delivered client work.

use viz_protocol::ThreadId;

/// Monotonic identifier for one live WebSocket connection session.
///
/// `SessionId(0)` is the inactive sentinel used while disconnected or switching
/// environments so late replies from a prior connection are dropped at the
/// reducer boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadWatch {
    pub thread: ThreadId,
    pub generation: super::Ticket,
}

/// A replacement watch keeps its predecessor live until the new baseline.
#[derive(Debug, Clone, Copy, Default)]
pub enum WatchPhase {
    #[default]
    Closed,
    Loading {
        requested: ThreadWatch,
        previous: Option<ThreadWatch>,
    },
    Live(ThreadWatch),
}

impl WatchPhase {
    #[must_use]
    pub const fn live(self) -> Option<ThreadWatch> {
        match self {
            Self::Closed => None,
            Self::Loading { previous, .. } => previous,
            Self::Live(watch) => Some(watch),
        }
    }

    #[must_use]
    pub const fn requested(self) -> Option<ThreadWatch> {
        match self {
            Self::Loading { requested, .. } => Some(requested),
            Self::Closed | Self::Live(_) => None,
        }
    }

    /// The newest watch: the one requested, else the live one.
    #[must_use]
    pub const fn latest(self) -> Option<ThreadWatch> {
        match self {
            Self::Closed => None,
            Self::Loading { requested, .. } => Some(requested),
            Self::Live(watch) => Some(watch),
        }
    }

    /// Whether a thread change from `watch` belongs to the live watch. The
    /// requested watch's `baseline` makes it live, replacing its
    /// predecessor; until then the predecessor's changes still apply.
    pub fn accept(&mut self, watch: ThreadWatch, baseline: bool) -> bool {
        if baseline && self.requested() == Some(watch) {
            *self = Self::Live(watch);
        }
        self.live() == Some(watch)
    }

    pub const fn begin(&mut self, requested: ThreadWatch) {
        *self = Self::Loading {
            requested,
            previous: self.live(),
        };
    }

    pub fn fail(&mut self, requested: ThreadWatch) -> bool {
        if self.requested() != Some(requested) {
            return false;
        }
        *self = self.live().map_or(Self::Closed, Self::Live);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Ticket;

    #[test]
    fn a_replacement_takes_over_at_its_baseline() {
        let mut tickets = Ticket::default();
        let old = ThreadWatch {
            thread: ThreadId::from_u128(1),
            generation: tickets.next(),
        };
        let new = ThreadWatch {
            thread: ThreadId::from_u128(2),
            generation: tickets.next(),
        };
        let mut phase = WatchPhase::Live(old);
        phase.begin(new);
        assert!(
            phase.accept(old, false),
            "the predecessor applies while loading"
        );
        assert!(!phase.accept(new, false), "a delta precedes its baseline");
        assert!(phase.accept(new, true));
        assert!(
            !phase.accept(old, false),
            "the predecessor is stale once replaced"
        );
        assert!(
            !phase.accept(old, true),
            "a stale baseline cannot revive it"
        );
    }
}
