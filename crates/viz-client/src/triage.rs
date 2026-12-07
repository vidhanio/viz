//! Triage presentation derived from directory facts.
use std::cmp::Reverse;

use viz_protocol::{Standing, ThreadId, ThreadStatus, ThreadSummary};

/// The part of the thread list a thread belongs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Shelf {
    /// Running, queued, or waiting for work it delegated.
    Working,
    Active,
    Settled,
    Archived,
}

/// Why a thread wants the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attention {
    /// The agent awaits an answer.
    Question,
    /// Its last run failed, unseen.
    Failure,
    /// Something finished, unseen.
    Unread,
}

/// Presentation of an opened or unopened thread.
pub trait ThreadTriage {
    fn shelf(&self) -> Shelf;
    fn attention(&self) -> Option<Attention>;
    fn triage_order(&self) -> (Shelf, bool, Reverse<i64>, Reverse<ThreadId>);
}

impl ThreadTriage for ThreadSummary {
    fn shelf(&self) -> Shelf {
        if self.lifecycle.archived {
            Shelf::Archived
        } else if matches!(self.lifecycle.standing, Standing::Settled { .. }) {
            Shelf::Settled
        } else if self.awaiting_question
            || self.status == ThreadStatus::Working
            || self.waiting_on > 0
        {
            Shelf::Working
        } else {
            Shelf::Active
        }
    }

    fn attention(&self) -> Option<Attention> {
        if self.awaiting_question {
            Some(Attention::Question)
        } else if !self.lifecycle.unread {
            None
        } else if self.status == ThreadStatus::Failed {
            Some(Attention::Failure)
        } else {
            Some(Attention::Unread)
        }
    }

    fn triage_order(&self) -> (Shelf, bool, Reverse<i64>, Reverse<ThreadId>) {
        let group = self.shelf();
        let time = match (group, self.lifecycle.standing) {
            (Shelf::Settled, Standing::Settled { at }) => at,
            _ => self.updated_at,
        };
        (
            group,
            group == Shelf::Working && !self.awaiting_question,
            Reverse(time),
            Reverse(self.id),
        )
    }
}
