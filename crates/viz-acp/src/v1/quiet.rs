//! When a v1 harness's autonomous turn is over.
//!
//! v1 reports no foreground state outside a prompt, so the end of output the
//! harness sends on its own has to be inferred: the turn ends once the harness
//! goes quiet with no tool calls open, and gives up on tools that never close.

use std::time::{Duration, Instant};

/// An autonomous turn with no open tools ends after this long without updates.
const QUIET: Duration = Duration::from_secs(4);
/// An autonomous turn must return control even if its tools never finish.
const TOOLS: Duration = Duration::from_secs(120);

/// How the inference ended a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expired {
    /// The harness went quiet with no tools open.
    Quiet,
    /// Tools stayed open past [`TOOLS`].
    Tools,
}

#[derive(Debug, Clone, Copy)]
pub struct Quiet {
    tools_open: bool,
    deadline: Instant,
}

impl Quiet {
    pub fn new(now: Instant) -> Self {
        Self {
            tools_open: false,
            deadline: now + QUIET,
        }
    }

    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Restarts the quiet period after a publish. Reports from tools that stay
    /// open do not push the tool deadline back.
    pub fn published(&mut self, has_open_tools: bool, now: Instant) {
        self.deadline = match (has_open_tools, self.tools_open) {
            (true, true) => self.deadline,
            (true, false) => now + TOOLS,
            (false, _) => now + QUIET,
        };
        self.tools_open = has_open_tools;
    }

    pub const fn expired(&self) -> Expired {
        if self.tools_open {
            Expired::Tools
        } else {
            Expired::Quiet
        }
    }
}
