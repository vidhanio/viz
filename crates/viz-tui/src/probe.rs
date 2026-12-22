//! Unified startup terminal capability-probe policy.
//!
//! Appearance detection, Kitty keyboard enhancement detection, and
//! `ratatui-image` graphics probing all share this single decision so no layer
//! emits blocking terminal queries under multiplexers, `TERM=dumb`, missing
//! `TERM`, non-TTY streams, or test PTYs.

use std::{ffi::OsString, io::IsTerminal as _};

/// What terminal capability probing is safe in the current environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbePlan {
    /// No capability queries; inline image graphics are disabled.
    TextOnly,
    /// No capability queries; halfblocks graphics are safe (multiplexers).
    Halfblocks,
    /// Interactive terminal: capability queries are safe once at startup.
    Query,
}

impl ProbePlan {
    /// Whether blocking terminal capability queries are allowed.
    #[must_use]
    pub const fn allows_queries(self) -> bool {
        matches!(self, Self::Query)
    }

    /// Whether inline image protocols should be prepared and fetched.
    #[must_use]
    pub const fn inline_images(self) -> bool {
        !matches!(self, Self::TextOnly)
    }
}

/// Which standard streams are attached to an interactive terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tty {
    /// Both stdin and stdout are terminals.
    Interactive,
    /// Only stdin is a terminal.
    StdinOnly,
    /// Only stdout is a terminal.
    StdoutOnly,
    /// Neither stream is a terminal.
    None,
}

impl Tty {
    /// Detects the current process's standard terminal state.
    #[must_use]
    pub fn current() -> Self {
        match (
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ) {
            (true, true) => Self::Interactive,
            (true, false) => Self::StdinOnly,
            (false, true) => Self::StdoutOnly,
            (false, false) => Self::None,
        }
    }

    const fn stdin(self) -> bool {
        matches!(self, Self::Interactive | Self::StdinOnly)
    }

    const fn stdout(self) -> bool {
        matches!(self, Self::Interactive | Self::StdoutOnly)
    }
}

/// Computes the single startup probe policy for every terminal-capability
/// consumer.
///
/// Multiplexer variables (`$TMUX`, `$ZELLIJ`, `$STY`) suppress probing by
/// presence — even an empty value — because the multiplexer can intercept or
/// hang on query escape sequences. Missing, empty, or `"dumb"` `$TERM` and
/// non-TTY streams also suppress probing and disable inline graphics.
pub fn startup_probe(mut env: impl FnMut(&str) -> Option<OsString>, tty: Tty) -> ProbePlan {
    if !tty.stdin() || !tty.stdout() {
        return ProbePlan::TextOnly;
    }
    let term_blocked = env("TERM").is_none_or(|value| {
        let term = value.to_string_lossy();
        let trimmed = term.trim();
        trimmed.is_empty() || trimmed.eq_ignore_ascii_case("dumb")
    });
    if term_blocked {
        return ProbePlan::TextOnly;
    }
    let multiplexed = ["TMUX", "ZELLIJ", "STY"]
        .iter()
        .any(|name| env(name).is_some())
        || env("TERM").is_some_and(|value| {
            let term = value.to_string_lossy().to_ascii_lowercase();
            term.trim().starts_with("tmux") || term.trim().starts_with("screen")
        });
    if multiplexed {
        ProbePlan::Halfblocks
    } else {
        ProbePlan::Query
    }
}

/// Convenience wrapper applying [`startup_probe`] to the process environment.
#[must_use]
pub fn detect_probe() -> ProbePlan {
    startup_probe(|name| std::env::var_os(name), Tty::current())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{ProbePlan, Tty, startup_probe};

    fn interactive(name: &str) -> Option<OsString> {
        (name == "TERM").then(|| OsString::from("xterm-256color"))
    }

    #[test]
    fn non_tty_and_blocked_term_never_probe() {
        assert_eq!(
            startup_probe(interactive, Tty::StdoutOnly),
            ProbePlan::TextOnly
        );
        assert_eq!(
            startup_probe(interactive, Tty::StdinOnly),
            ProbePlan::TextOnly
        );
        assert_eq!(startup_probe(interactive, Tty::None), ProbePlan::TextOnly);
        assert_eq!(
            startup_probe(|_| None, Tty::Interactive),
            ProbePlan::TextOnly
        );
        assert_eq!(
            startup_probe(
                |name| (name == "TERM").then(|| OsString::from("dumb")),
                Tty::Interactive
            ),
            ProbePlan::TextOnly
        );
        assert_eq!(
            startup_probe(interactive, Tty::Interactive),
            ProbePlan::Query
        );
    }

    #[test]
    #[expect(
        clippy::excessive_nesting,
        reason = "table-driven probe assertions keep all multiplexer cases together"
    )]
    fn multiplexer_presence_even_empty_suppresses_probing() {
        for variable in ["TMUX", "ZELLIJ", "STY"] {
            for value in [OsString::from("1"), OsString::new()] {
                let plan = startup_probe(
                    |name| {
                        if name == variable {
                            Some(value.clone())
                        } else {
                            interactive(name)
                        }
                    },
                    Tty::Interactive,
                );
                assert_eq!(
                    plan,
                    ProbePlan::Halfblocks,
                    "{variable}={value:?} must suppress probing"
                );
                assert!(!plan.allows_queries());
                assert!(plan.inline_images());
            }
        }
    }

    #[test]
    fn term_tmux_and_screen_are_treated_as_multiplexers() {
        for term in ["tmux", "tmux-256color", "screen", "screen-256color"] {
            let plan = startup_probe(
                |name| (name == "TERM").then(|| OsString::from(term)),
                Tty::Interactive,
            );
            assert_eq!(plan, ProbePlan::Halfblocks, "TERM={term}");
            assert!(!plan.allows_queries());
            assert!(plan.inline_images());
        }
    }
}
