//! Optimistic workspace mutations keyed by request ticket and fenced by
//! the workspace sequence that published their result.

use std::collections::HashMap;

use viz_protocol::{Project, ThreadId, ThreadSummary};

use super::Ticket;

#[derive(Debug, Clone)]
pub struct PendingEdit<T> {
    ticket: Ticket,
    pub value: T,
    acknowledged: Option<u64>,
}

impl<T> PendingEdit<T> {
    pub const fn new(ticket: Ticket, value: T) -> Self {
        Self {
            ticket,
            value,
            acknowledged: None,
        }
    }

    fn retain_after_ack(&mut self, ticket: Ticket, rev: u64, applied: u64) -> bool {
        if self.ticket != ticket {
            return true;
        }
        self.acknowledged = Some(rev);
        applied < rev
    }

    fn awaiting(&self, rev: u64) -> bool {
        self.acknowledged.is_none_or(|ack| rev < ack)
    }
}

/// Pending project and thread values projected over authoritative workspace
/// data.
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    pub projects: HashMap<String, PendingEdit<Project>>,
    pub threads: HashMap<ThreadId, PendingEdit<ThreadSummary>>,
}

impl Overlay {
    /// Holds the edit until both its own RPC ack and that sequence are present.
    pub fn acknowledge(&mut self, ticket: Ticket, rev: u64, applied: u64) {
        self.projects
            .retain(|_, edit| edit.retain_after_ack(ticket, rev, applied));
        self.threads
            .retain(|_, edit| edit.retain_after_ack(ticket, rev, applied));
    }

    /// Advances the revision of authoritative workspace data.
    pub fn advance(&mut self, rev: u64) {
        self.projects.retain(|_, edit| edit.awaiting(rev));
        self.threads.retain(|_, edit| edit.awaiting(rev));
    }

    /// Rolls back the edit after an unsuccessful request.
    pub fn finish(&mut self, ticket: Ticket) {
        self.projects.retain(|_, edit| edit.ticket != ticket);
        self.threads.retain(|_, edit| edit.ticket != ticket);
    }

    /// Discards all outstanding overrides on disconnection.
    pub fn clear(&mut self) {
        self.projects.clear();
        self.threads.clear();
    }
}
