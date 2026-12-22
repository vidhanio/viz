use std::{
    collections::HashMap,
    io::{self, Write as _},
};

use serde::Serialize;
use serde_json::Value;
use viz_protocol::{
    ChildSummary, Entry, EntryData, EntryPage, HarnessInfo, HarnessOption, HarnessProbeState,
    Knowledge, OptionChoice, OptionKind, PlanStatus, Question, SearchHit, SendOutcome,
    SubscriptionUsage, ThreadDetail, ThreadSummary, Timer, TurnId, TurnOutcome, TurnSummary,
    UsageStatus, WaitOutcome,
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
            Self::write_json(&serde_json::json!({ "kind": "ok" }))
        } else {
            line(&mut io::stdout().lock())?;
            Ok(())
        }
    }

    pub fn entries(self, page: &EntryPage) -> Result<()> {
        if self.json {
            Self::write_json(page)
        } else {
            write_entry_page(page, &mut io::stdout().lock())?;
            Ok(())
        }
    }
}

struct PageTurn<'a> {
    turn_id: Option<&'a TurnId>,
    summary: Option<&'a TurnSummary>,
    entries: Vec<&'a Entry>,
}

impl PageTurn<'_> {
    fn contains(&self, id: &TurnId) -> bool {
        self.turn_id == Some(id) || self.summary.is_some_and(|summary| &summary.id == id)
    }
}

fn page_turns<'a>(entries: &'a [Entry], turns: &'a [TurnSummary]) -> Vec<PageTurn<'a>> {
    let summaries: HashMap<&TurnId, &TurnSummary> =
        turns.iter().map(|summary| (&summary.id, summary)).collect();
    let mut groups: Vec<PageTurn<'a>> = Vec::new();
    for entry in entries {
        let turn_id = entry.turn_id.as_ref();
        let extends_last = groups.last().is_some_and(|group| group.turn_id == turn_id);
        if !extends_last {
            groups.push(PageTurn {
                turn_id,
                summary: turn_id.and_then(|id| summaries.get(id).copied()),
                entries: Vec::new(),
            });
        }
        if let Some(group) = groups.last_mut() {
            group.entries.push(entry);
        }
    }
    let mut ordered: Vec<&TurnSummary> = turns.iter().collect();
    ordered.sort_by_key(|summary| summary.seq);
    for summary in ordered {
        if summary.status.outcome().is_none()
            || groups.iter().any(|group| group.contains(&summary.id))
        {
            continue;
        }
        let position = groups
            .iter()
            .position(|group| group.summary.is_some_and(|known| known.seq > summary.seq))
            .unwrap_or(groups.len());
        groups.insert(
            position,
            PageTurn {
                turn_id: Some(&summary.id),
                summary: Some(summary),
                entries: Vec::new(),
            },
        );
    }
    groups
}

fn write_entry_page(page: &EntryPage, out: &mut dyn io::Write) -> io::Result<()> {
    let groups = page_turns(&page.entries, &page.turns);
    for (index, group) in groups.iter().enumerate() {
        for &entry in &group.entries {
            entry.write_text(out)?;
        }
        if let Some(summary) = group.summary
            && let Some(outcome) = summary.status.outcome()
            && outcome != TurnOutcome::Completed
        {
            if group.entries.is_empty() {
                writeln!(out, "> {}", summary.prompt.text)?;
            }
            if groups[index + 1..]
                .iter()
                .any(|later| later.contains(&summary.id))
            {
                continue;
            }
            write!(out, "[{}]", summary.status.wire_name())?;
            if let Some(error) = &summary.error {
                write!(out, " {error}")?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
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
        let settings = &self.summary.settings;
        let harness = self.summary.harness.as_deref().unwrap_or("-");
        let model = settings.model.as_deref().unwrap_or("-");
        let thinking = settings.thinking.as_deref().unwrap_or("-");
        writeln!(
            out,
            "  harness: {harness} model: {model} thinking: {thinking}"
        )?;
        if !settings.options.is_empty() {
            let options = settings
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
        Ok(())
    }
}
impl Text for Question {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let Self::Form {
            id,
            message,
            fields,
        } = self;
        writeln!(out, "question {id}: {message}")?;
        for field in fields {
            writeln!(out, "  --field {}=… {}", field.id, field.label)?;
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
impl Text for SendOutcome {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        match self {
            Self::Started(turn) => turn.write_text(out),
            Self::Steering { turn_id } => writeln!(out, "steering {turn_id}"),
        }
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
            Self::Plan { entries } => {
                writeln!(out, "[plan]")?;
                for entry in entries {
                    let mark = match entry.status {
                        PlanStatus::Pending => ' ',
                        PlanStatus::InProgress => '~',
                        PlanStatus::Completed => 'x',
                    };
                    writeln!(out, "  [{mark}] {}", entry.content)?;
                }
                Ok(())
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
            Self::Discarded { error } => match error {
                Some(error) => writeln!(out, "discarded: {error}"),
                None => writeln!(out, "discarded"),
            },
        }
    }
}
impl Text for HarnessInfo {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let default = if self.default { " (default)" } else { "" };
        writeln!(out, "{:<16} {}{default}", self.id, self.name)?;
        writeln!(out, "  state: {}", probe_state_label(&self.probe_state))?;
        write_harness_models(out, self)?;
        write_harness_options(out, self)
    }
}

fn probe_state_label(state: &HarnessProbeState) -> String {
    match state {
        HarnessProbeState::Unprobed => "unprobed".to_owned(),
        HarnessProbeState::Probing => "probing".to_owned(),
        HarnessProbeState::Ready => "ready".to_owned(),
        HarnessProbeState::Stale { message } => format!("stale: {message}"),
        HarnessProbeState::NeedsAuth { message } => format!("needs_auth: {message}"),
        HarnessProbeState::Unavailable { message } => format!("unavailable: {message}"),
    }
}

fn choice_label(choice: &OptionChoice) -> String {
    if choice.name.is_empty() || choice.name == choice.value {
        choice.value.clone()
    } else {
        format!("{} ({})", choice.value, choice.name)
    }
}

fn write_harness_models(out: &mut dyn io::Write, harness: &HarnessInfo) -> io::Result<()> {
    let model_option = HarnessOption::find_model_option(&harness.options);
    let mut models: Vec<(String, String)> = Vec::new();
    if let Some(option) = model_option
        && let OptionKind::Select { choices, .. } = &option.kind
    {
        for choice in choices {
            let label = if choice.name.is_empty() || choice.name == choice.value {
                String::new()
            } else {
                format!(" ({})", choice.name)
            };
            models.push((choice.value.clone(), label));
        }
    }
    for model in harness.model_thinking.keys() {
        if !models.iter().any(|(value, _)| value == model) {
            models.push((model.clone(), String::new()));
        }
    }
    if models.is_empty() {
        return Ok(());
    }
    let default_model = model_option.and_then(|option| match &option.kind {
        OptionKind::Select { value, .. } => Some(value.as_str()),
        OptionKind::Boolean { .. } => None,
    });
    writeln!(out, "  models:")?;
    for (model, label) in models {
        let default = if default_model == Some(model.as_str()) {
            " (default)"
        } else {
            ""
        };
        let thinking = match harness.model_thinking.get(&model) {
            Some(Knowledge::Known(choices)) if choices.is_empty() => "none".to_owned(),
            Some(Knowledge::Known(choices)) => choices
                .iter()
                .map(choice_label)
                .collect::<Vec<_>>()
                .join(", "),
            Some(Knowledge::Unknown) | None => "unknown".to_owned(),
            Some(Knowledge::Unsupported) => "unsupported".to_owned(),
        };
        writeln!(out, "    {model}{label}{default}  thinking: {thinking}")?;
    }
    Ok(())
}

fn write_harness_options(out: &mut dyn io::Write, harness: &HarnessInfo) -> io::Result<()> {
    let options: Vec<&HarnessOption> = harness
        .options
        .iter()
        .filter(|option| !option.is_reserved())
        .collect();
    if options.is_empty() {
        return Ok(());
    }
    writeln!(out, "  options:")?;
    for option in options {
        let value = match &option.kind {
            OptionKind::Select { value, choices } => {
                let choices = choices
                    .iter()
                    .map(choice_label)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{value} (choices: {choices})")
            }
            OptionKind::Boolean { value } => format!("{value} (boolean)"),
        };
        writeln!(out, "    {} {}: {value}", option.id, option.name)?;
    }
    Ok(())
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

#[cfg(test)]
mod tests;
