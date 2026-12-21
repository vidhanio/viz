//! Prompt-trigger classification for the mock ACP harness.

/// Prompt triggers actively exercised by the workspace test suite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scenario<'a> {
    Echo,
    NoReply,
    Sh(&'a str),
    Remember(&'a str),
    Ask,
    AskTyped,
    AskEmpty,
    AskWhileCancelling,
    AskThenEnd,
    AskWithdraw,
    FormScroll,
    Question,
    ExpireQuestion(&'a str),
    WaitCancel,
    SteerTool(&'a str),
    Mixed,
    Tool,
    ToolKinds,
    NativeDiff,
    SearchUpdate,
    ApproveReadEdit,
    ApprovePersistent,
    ApproveBoth,
    ApproveAlwaysOnly,
    ApproveRejectOnly,
    ApproveLinked,
    ApproveUnseen,
    Settings,
    Configured,
    Compact,
    Tokens {
        input: u64,
        output: u64,
        cached_read: Option<u64>,
    },
    Usage {
        used: u64,
        size: u64,
    },
    Flood {
        count: usize,
        done: &'a str,
    },
    PacedFlood {
        gate: &'a str,
        count: usize,
        delay_ms: u64,
        done: &'a str,
    },
    SpawnChild,
    SessionId,
    Notice,
    NoticeHold(&'a str),
    Commands,
    Markdown,
    Plan,
    ImageBad,
    Refuse,
    Crash,
    SystemPrompt,
    RestoredBy,
    OpenQuestion,
    InspectPrompt,
    Stall(&'a str),
    BigTool(&'a str),
    BigDiff(&'a str),
    Entries {
        count: usize,
        size: usize,
    },
    Churn {
        count: usize,
        size: usize,
    },
    PartialProse(&'a str),
    Stubborn(&'a str),
    Hold(&'a str),
    SteerTools(&'a str),
    SteerConsecutive(&'a str),
    SteerFormTool(&'a str),
    SteerPermissionTool(&'a str),
    SteerCrash(&'a str),
    WaitCancelCount(&'a str),
    PlanInterleave,
    EmptyPlan,
}

impl<'a> Scenario<'a> {
    /// Classifies a prompt after system-prompt and transcript-context
    /// stripping.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "one ordered trigger table mirrors the fixture's prompt grammar"
    )]
    pub fn classify(prompt: &'a str) -> Self {
        if prompt == "NO_REPLY" || prompt.ends_with(" NO_REPLY") {
            return Self::NoReply;
        }
        if let Some(command) = prompt.strip_prefix("sh ") {
            return Self::Sh(command);
        }
        if let Some(note) = prompt.strip_prefix("remember ") {
            return Self::Remember(note);
        }
        match prompt {
            "ask" => return Self::Ask,
            "ask-typed" => return Self::AskTyped,
            "ask-empty" => return Self::AskEmpty,
            "ask-while-cancelling" => return Self::AskWhileCancelling,
            "ask-then-end" => return Self::AskThenEnd,
            "ask-withdraw" => return Self::AskWithdraw,
            "form-scroll" => return Self::FormScroll,
            "question" => return Self::Question,
            "wait-cancel" => return Self::WaitCancel,
            "mixed" => return Self::Mixed,
            "tool" => return Self::Tool,
            "tool-kinds" => return Self::ToolKinds,
            "native-diff" => return Self::NativeDiff,
            "search-update" => return Self::SearchUpdate,
            "approve-read-edit" => return Self::ApproveReadEdit,
            "approve-persistent" => return Self::ApprovePersistent,
            "approve-both" => return Self::ApproveBoth,
            "approve-always-only" => return Self::ApproveAlwaysOnly,
            "approve-reject-only" => return Self::ApproveRejectOnly,
            "approve-linked" => return Self::ApproveLinked,
            "approve-unseen" => return Self::ApproveUnseen,
            "settings" => return Self::Settings,
            "configured" => return Self::Configured,
            "compact" => return Self::Compact,
            "spawn-child" => return Self::SpawnChild,
            "session-id" => return Self::SessionId,
            "notice" => return Self::Notice,
            "commands" => return Self::Commands,
            "markdown" => return Self::Markdown,
            "plan" => return Self::Plan,
            "plan-interleave" => return Self::PlanInterleave,
            "empty-plan" => return Self::EmptyPlan,
            "image-bad" => return Self::ImageBad,
            "refuse" => return Self::Refuse,
            "crash" => return Self::Crash,
            "system-prompt" => return Self::SystemPrompt,
            "restored-by" => return Self::RestoredBy,
            "open-question" => return Self::OpenQuestion,
            _ => {}
        }
        if prompt.starts_with("inspect-prompt") {
            return Self::InspectPrompt;
        }
        if let Some(gate) = prompt.strip_prefix("expire-question ") {
            return Self::ExpireQuestion(gate.trim());
        }
        if let Some(rest) = prompt.strip_prefix("tokens ")
            && let Some(scenario) = parse_tokens(rest)
        {
            return scenario;
        }
        if let Some(rest) = prompt.strip_prefix("usage ")
            && let Some((used, size)) = parse_pair(rest)
        {
            return Self::Usage { used, size };
        }
        if let Some(rest) = prompt.strip_prefix("flood ")
            && let Some((count, done)) = rest.split_once(' ')
            && let Ok(count) = count.parse()
        {
            return Self::Flood { count, done };
        }
        if let Some(rest) = prompt.strip_prefix("paced-flood ") {
            let mut parts = rest.split_whitespace();
            if let (Some(gate), Some(count), Some(delay), Some(done)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
                && let (Ok(count), Ok(delay_ms)) = (count.parse(), delay.parse())
            {
                return Self::PacedFlood {
                    gate,
                    count,
                    delay_ms,
                    done,
                };
            }
        }
        if let Some(rest) = prompt.strip_prefix("notice-hold ") {
            return Self::NoticeHold(rest);
        }
        if let Some(rest) = prompt.strip_prefix("stall ") {
            return Self::Stall(rest.trim());
        }
        if let Some(rest) = prompt.strip_prefix("big-tool ") {
            return Self::BigTool(rest);
        }
        if let Some(rest) = prompt.strip_prefix("big-diff ") {
            return Self::BigDiff(rest);
        }
        if let Some(rest) = prompt.strip_prefix("entries ")
            && let Some((count, size)) = parse_count_size(rest)
        {
            return Self::Entries { count, size };
        }
        if let Some(rest) = prompt.strip_prefix("churn ")
            && let Some((count, size)) = parse_count_size(rest)
        {
            return Self::Churn { count, size };
        }
        if let Some(rest) = prompt.strip_prefix("partial-prose ") {
            return Self::PartialProse(rest);
        }
        if let Some(rest) = prompt.strip_prefix("stubborn ") {
            return Self::Stubborn(rest);
        }
        if let Some(rest) = prompt.strip_prefix("hold ") {
            return Self::Hold(rest);
        }
        if let Some(rest) = prompt.strip_prefix("steer-tool ") {
            return Self::SteerTool(rest.trim());
        }
        if let Some(rest) = prompt.strip_prefix("steer-tools ") {
            return Self::SteerTools(rest.trim());
        }
        if let Some(rest) = prompt.strip_prefix("steer-consecutive ") {
            return Self::SteerConsecutive(rest.trim());
        }
        if let Some(rest) = prompt.strip_prefix("steer-form-tool ") {
            return Self::SteerFormTool(rest.trim());
        }
        if let Some(rest) = prompt.strip_prefix("steer-permission-tool ") {
            return Self::SteerPermissionTool(rest.trim());
        }
        if let Some(rest) = prompt.strip_prefix("steer-crash ") {
            return Self::SteerCrash(rest.trim());
        }
        if let Some(rest) = prompt.strip_prefix("wait-cancel-count ") {
            return Self::WaitCancelCount(rest.trim());
        }
        Self::Echo
    }
}

fn parse_tokens(rest: &str) -> Option<Scenario<'_>> {
    let values = rest
        .split_whitespace()
        .map(|value| value.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let input = *values.first()?;
    let output = *values.get(1)?;
    let cached_read = values.get(2).copied();
    Some(Scenario::Tokens {
        input,
        output,
        cached_read,
    })
}

fn parse_pair(rest: &str) -> Option<(u64, u64)> {
    let mut values = rest.split_whitespace();
    let used = values.next()?.parse().ok()?;
    let size = values.next()?.parse().ok()?;
    Some((used, size))
}

fn parse_count_size(rest: &str) -> Option<(usize, usize)> {
    let mut values = rest.split_whitespace();
    let count = values.next()?.parse().ok()?;
    let size = values.next().map_or(Ok(1usize), str::parse).ok()?;
    Some((count, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_simple_triggers_and_fallbacks() {
        assert_eq!(Scenario::classify("hello"), Scenario::Echo);
        assert_eq!(Scenario::classify("settings"), Scenario::Settings);
        assert_eq!(Scenario::classify("configured"), Scenario::Configured);
        assert_eq!(Scenario::classify("compact"), Scenario::Compact);
        assert_eq!(Scenario::classify("notice"), Scenario::Notice);
        assert_eq!(Scenario::classify("NO_REPLY"), Scenario::NoReply);
        assert_eq!(Scenario::classify("reply with NO_REPLY"), Scenario::NoReply);
        assert_eq!(
            Scenario::classify("inspect-prompt-with-extra"),
            Scenario::InspectPrompt
        );
        assert_eq!(Scenario::classify("/unknown"), Scenario::Echo);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table exercises every parameterized prompt trigger"
    )]
    fn classifies_parameterized_triggers() {
        assert_eq!(Scenario::classify("sh echo hi"), Scenario::Sh("echo hi"));
        assert_eq!(
            Scenario::classify("remember a note"),
            Scenario::Remember("a note")
        );
        assert_eq!(
            Scenario::classify("hold /tmp/gate"),
            Scenario::Hold("/tmp/gate")
        );
        assert_eq!(
            Scenario::classify("stall /tmp/gate "),
            Scenario::Stall("/tmp/gate")
        );
        assert_eq!(
            Scenario::classify("expire-question /tmp/gate "),
            Scenario::ExpireQuestion("/tmp/gate")
        );
        assert_eq!(
            Scenario::classify("big-tool /tmp/release"),
            Scenario::BigTool("/tmp/release")
        );
        assert_eq!(
            Scenario::classify("partial-prose /tmp/gate"),
            Scenario::PartialProse("/tmp/gate")
        );
        assert_eq!(
            Scenario::classify("notice-hold /tmp/gate"),
            Scenario::NoticeHold("/tmp/gate")
        );
        assert_eq!(
            Scenario::classify("flood 100 /tmp/done"),
            Scenario::Flood {
                count: 100,
                done: "/tmp/done"
            }
        );
        assert_eq!(
            Scenario::classify("entries 230 10"),
            Scenario::Entries {
                count: 230,
                size: 10
            }
        );
        assert_eq!(
            Scenario::classify("entries 3"),
            Scenario::Entries { count: 3, size: 1 }
        );
        assert_eq!(
            Scenario::classify("churn 210 180000"),
            Scenario::Churn {
                count: 210,
                size: 180_000
            }
        );
        assert_eq!(
            Scenario::classify("tokens 100 10 7"),
            Scenario::Tokens {
                input: 100,
                output: 10,
                cached_read: Some(7)
            }
        );
        assert_eq!(
            Scenario::classify("tokens 150 30"),
            Scenario::Tokens {
                input: 150,
                output: 30,
                cached_read: None
            }
        );
        assert_eq!(
            Scenario::classify("usage 10 100"),
            Scenario::Usage {
                used: 10,
                size: 100
            }
        );
    }

    #[test]
    fn malformed_parameterized_prompts_fall_back_to_echo() {
        assert_eq!(Scenario::classify("tokens nope"), Scenario::Echo);
        assert_eq!(Scenario::classify("usage nope"), Scenario::Echo);
        assert_eq!(Scenario::classify("entries nope"), Scenario::Echo);
        assert_eq!(Scenario::classify("flood 100"), Scenario::Echo);
    }
}
