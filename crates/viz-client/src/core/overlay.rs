//! Optimistic workspace mutations keyed by their request ticket.

use std::collections::HashMap;

use viz_protocol::{Project, ThreadId, ThreadSummary};

use super::Ticket;

/// Pending project and thread values projected over authoritative workspace
/// data.
#[derive(Debug, Clone, Default)]
pub struct Overlay {
    pub projects: HashMap<String, (Ticket, Project)>,
    pub threads: HashMap<ThreadId, (Ticket, ThreadSummary)>,
}

impl Overlay {
    /// Discards overrides whose request just finished.
    pub fn finish(&mut self, ticket: Ticket) {
        self.projects.retain(|_, (current, _)| *current != ticket);
        self.threads.retain(|_, (current, _)| *current != ticket);
    }

    /// Discards all outstanding overrides on disconnection.
    pub fn clear(&mut self) {
        self.projects.clear();
        self.threads.clear();
    }
}
