use std::io::{self, Write as _};

use serde::Serialize;
use serde_json::Value;
use viz_protocol::{
    ChildSummary, Entry, EntryData, GitDiff, GitStatus, HarnessInfo, Question, Response, SearchHit,
    SubscriptionUsage, ThreadDetail, ThreadSummary, Timer, TurnOutcome, TurnSummary, UsageStatus,
    WaitOutcome,
};

use crate::error::Result;
#[derive(Debug, Clone, Copy)]
pub struct Output {
    json: bool,
}
impl Output {
    #[must_use]
    pub const fn new(json: bool) -> Self {
        Self { json }
    }

    #[must_use]
    pub const fn is_json(self) -> bool {
        self.json
    }

    fn write_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
        let mut out = io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, value)?;
        writeln!(out)?;
        Ok(())
    }

    pub fn print<T: Serialize + Text + ?Sized>(self, value: &T) -> Result<()> {
        if self.json {
            Self::write_json(value)
        } else {
            value.write_text(&mut io::stdout().lock())?;
            Ok(())
        }
    }

    pub fn ok(self, line: impl FnOnce(&mut dyn io::Write) -> io::Result<()>) -> Result<()> {
        if self.json {
            Self::write_json(&Response::Ok)
        } else {
            line(&mut io::stdout().lock())?;
            Ok(())
        }
    }

    pub fn entries(self, response: &Response, entries: &[Entry]) -> Result<()> {
        if self.json {
            Self::write_json(response)
        } else {
            entries.write_text(&mut io::stdout().lock())?;
            Ok(())
        }
    }
}
pub trait Text {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()>;
}
impl<T: Text> Text for [T] {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        self.iter().try_for_each(|value| value.write_text(out))
    }
}
pub trait WireName: Serialize {
    #[must_use]
    fn wire_name(&self) -> String {
        match serde_json::to_value(self) {
            Ok(Value::String(name)) => name,
            Ok(other) => other.to_string(),
            Err(error) => error.to_string(),
        }
    }
}
impl<T: Serialize + ?Sized> WireName for T {}
impl Text for ThreadSummary {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let title = if self.title.is_empty() {
            "Untitled"
        } else {
            &self.title
        };
        let status = self.status.wire_name();
        writeln!(out, "{} {:<15} {title} {}", self.id, status, self.repo)
    }
}
impl Text for ThreadDetail {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        self.summary.write_text(out)?;
        writeln!(out, "  cwd: {}", self.summary.cwd)?;
        if let Some(worktree) = &self.summary.worktree {
            writeln!(out, "  worktree: {worktree}")?;
        }
        let harness = self.summary.harness.as_deref().unwrap_or("-");
        let model = self.summary.model.as_deref().unwrap_or("-");
        let permissions = self.permissions.wire_name();
        writeln!(
            out,
            "  harness: {harness} model: {model} permissions: {permissions}"
        )?;
        if !self.options.is_empty() {
            let options = self
                .options
                .iter()
                .map(|(name, value)| format!("{name}={value:?}"))
                .collect::<Vec<_>>()
                .join(" ");
            writeln!(out, "  options: {options}")?;
        }
        if let Some(question) = &self.pending_question {
            question.write_text(out)?;
        }
        if let Some(turn) = &self.running_turn {
            writeln!(out, "  running turn {}", turn.id)?;
        }
        for turn in &self.queued_turns {
            writeln!(out, "  queued turn {}", turn.id)?;
        }
        Ok(())
    }
}
impl Text for Question {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        match self {
            Self::Permission {
                id,
                tool,
                title,
                options,
            } => {
                writeln!(out, "question {id} (permission): {title}")?;
                writeln!(out, "  tool: {tool}")?;
                for option in options {
                    let kind = option.kind.wire_name();
                    writeln!(out, "  --option {} {} ({kind})", option.id, option.label)?;
                }
            }
            Self::Form {
                id,
                message,
                fields,
            } => {
                writeln!(out, "question {id}: {message}")?;
                for field in fields {
                    writeln!(out, "  --field {}=… {}", field.id, field.label)?;
                }
            }
        }
        Ok(())
    }
}
impl Text for TurnSummary {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let status = self.status.wire_name();
        writeln!(out, "{} {status:<12} {}", self.id, self.prompt.text)?;
        if let Some(error) = &self.error {
            writeln!(out, "  error: {error}")?;
        }
        Ok(())
    }
}
impl Text for Entry {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        self.data.write_text(out)
    }
}
impl Text for EntryData {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        match self {
            Self::Prompt { text, .. } => writeln!(out, "> {text}"),
            Self::Text { text } => writeln!(out, "{text}"),
            Self::Thought { text } => writeln!(out, "[thought] {text}"),
            Self::Tool(call) => {
                write!(out, "[tool {}] {}", call.status.wire_name(), call.title)?;
                if let Some(command) = &call.command {
                    write!(out, " $ {command}")?;
                }
                writeln!(out)?;
                if let Some(output) = &call.output {
                    writeln!(out, "{}", output.trim_end())?;
                }
                Ok(())
            }
            Self::Error { message } => writeln!(out, "[error] {message}"),
            Self::Compaction { summary } => writeln!(out, "[compaction] {summary}"),
            Self::TaskResult {
                title,
                status,
                summary,
                ..
            } => {
                writeln!(out, "[subagent {title} {}] {summary}", status.wire_name())
            }
        }
    }
}
impl Text for WaitOutcome {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        match self {
            Self::Completed {
                status,
                answer,
                error,
            } => {
                if *status == TurnOutcome::Completed {
                    return writeln!(out, "{}", answer.as_deref().unwrap_or("completed"));
                }
                match error {
                    Some(error) => writeln!(out, "{}: {error}", status.wire_name())?,
                    None => writeln!(out, "{}", status.wire_name())?,
                }
                if let Some(text) = answer.as_deref().filter(|text| !text.is_empty()) {
                    writeln!(out, "\npartial answer:\n{text}")?;
                }
                Ok(())
            }
            Self::WaitingQuestion { question } => question.write_text(out),
            Self::Timeout => writeln!(out, "timed out"),
        }
    }
}
impl Text for HarnessInfo {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let default = if self.default { " (default)" } else { "" };
        writeln!(out, "{:<16} {}{default}", self.id, self.name)
    }
}
impl Text for Timer {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let recurrence = self.recurrence.as_deref().unwrap_or("once");
        writeln!(
            out,
            "{} {} {} {recurrence} {}",
            self.id, self.bot, self.due_at, self.prompt
        )
    }
}
impl Text for ChildSummary {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let status = self.status.wire_name();
        writeln!(out, "{} {status:<15} {}", self.child.thread_id, self.title)?;
        if let Some(question) = &self.pending_question {
            question.write_text(out)?;
        }
        Ok(())
    }
}
impl Text for SearchHit {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        writeln!(out, "{} {}", self.thread_id, self.snippet)
    }
}
impl Text for GitStatus {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let branch = self.branch.as_deref().unwrap_or("(detached)");
        writeln!(out, "{} {branch}", self.root)?;
        for file in &self.files {
            let stage = if file.staged { "staged" } else { "unstaged" };
            let kind = file.status.wire_name();
            write!(out, "  {stage:<8} {kind:<12} {}", file.path)?;
            if let Some(previous) = &file.previous_path {
                write!(out, " <- {previous}")?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}
impl Text for GitDiff {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        if self.patch.is_empty() {
            writeln!(out, "(no changes)")
        } else {
            out.write_all(self.patch.as_bytes())
        }
    }
}

impl Text for SubscriptionUsage {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let plan = self
            .plan
            .as_deref()
            .map_or_else(String::new, |plan| format!(" ({plan})"));
        let status = match &self.status {
            UsageStatus::Available => String::new(),
            UsageStatus::Stale { message } => format!("  stale: {message}"),
            UsageStatus::Unsupported { message } => message.as_deref().map_or_else(
                || "  unsupported".to_owned(),
                |message| format!("  unsupported: {message}"),
            ),
            UsageStatus::Unavailable { message } => format!("  unavailable: {message}"),
        };
        writeln!(out, "{}{plan}{status}", self.provider.display_name())?;
        for window in &self.windows {
            write!(
                out,
                "  {:<20} {:>5.1}% used",
                window.label, window.used_percent
            )?;
            if let Some(resets_at) = window.resets_at {
                write!(out, "  resets {}", reset_label(resets_at))?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}

fn reset_label(resets_at: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    let remaining = resets_at.saturating_sub(now);
    if remaining <= 0 {
        return "now".to_owned();
    }
    let minutes = remaining / 60_000;
    let days = minutes / (24 * 60);
    let hours = (minutes / 60) % 24;
    let mins = minutes % 60;
    if days > 0 {
        format!("in {days}d {hours}h")
    } else if hours > 0 {
        format!("in {hours}h {mins}m")
    } else {
        format!("in {mins}m")
    }
}
