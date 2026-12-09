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

#[cfg(test)]
mod tests {
    use super::*;

    /// An autonomous turn waits out its tools, longer than its quiet period,
    /// and times out only if they stay open.
    #[test]
    fn an_autonomous_turn_waits_for_open_tools_then_gives_up() {
        let start = Instant::now();
        let mut quiet = Quiet::new(start);
        assert_eq!(quiet.deadline(), start + QUIET);

        let later = start + Duration::from_secs(1);
        quiet.published(true, later);
        assert_eq!(quiet.deadline(), later + TOOLS);
        quiet.published(true, later + Duration::from_secs(60));
        assert_eq!(quiet.deadline(), later + TOOLS);
        assert_eq!(quiet.expired(), Expired::Tools);

        let done = later + Duration::from_secs(90);
        quiet.published(false, done);
        assert_eq!(quiet.deadline(), done + QUIET);
        assert_eq!(quiet.expired(), Expired::Quiet);
    }
}
