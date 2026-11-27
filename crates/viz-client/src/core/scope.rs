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
