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
    for group in page_turns(&page.entries, &page.turns) {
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
mod tests {
    use std::collections::BTreeMap;

    use viz_protocol::{
        Entry, EntryData, EntryId, EntryPage, HarnessCapabilities, HarnessInfo, HarnessOption,
        HarnessProbeState, Knowledge, OptionCategory, OptionChoice, OptionKind, PlanEntry,
        PlanPriority, PlanStatus, Prompt, ThreadId, TurnId, TurnOrigin, TurnStatus, TurnSummary,
    };

    use super::{Text as _, write_entry_page};

    #[test]
    fn plan_entries_render_as_a_checklist() {
        let step = |content: &str, status| PlanEntry {
            content: content.into(),
            priority: PlanPriority::Medium,
            status,
        };
        let plan = EntryData::Plan {
            entries: vec![
                step("read the spec", PlanStatus::Completed),
                step("write the code", PlanStatus::InProgress),
                step("ship it", PlanStatus::Pending),
            ],
        };
        let mut out = Vec::new();
        plan.write_text(&mut out).expect("render plan");
        assert_eq!(
            String::from_utf8(out).expect("UTF-8"),
            "[plan]\n  [x] read the spec\n  [~] write the code\n  [ ] ship it\n"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one fixture renders the complete harness catalog shape"
    )]
    fn harness_info_renders_state_models_thinking_and_custom_options() {
        let choice = |value: &str, name: &str| OptionChoice {
            value: value.into(),
            name: name.into(),
            description: None,
            group: None,
        };
        let mut model_thinking = BTreeMap::new();
        model_thinking.insert("echo".to_owned(), Knowledge::Unsupported);
        model_thinking.insert(
            "deep".to_owned(),
            Knowledge::Known(vec![choice("low", "Low"), choice("high", "High")]),
        );
        let harness = HarnessInfo {
            id: "echo".into(),
            name: "Echo".into(),
            default: true,
            options: vec![
                HarnessOption {
                    id: "model".into(),
                    name: "Model".into(),
                    description: None,
                    category: Some(OptionCategory::Model),
                    kind: OptionKind::Select {
                        value: "echo".into(),
                        choices: vec![choice("echo", "Echo"), choice("deep", "Deep")],
                    },
                },
                HarnessOption {
                    id: "mode".into(),
                    name: "Access".into(),
                    description: None,
                    category: Some(OptionCategory::Mode),
                    kind: OptionKind::Select {
                        value: "full-access".into(),
                        choices: vec![choice("full-access", "Full access")],
                    },
                },
                HarnessOption {
                    id: "speed".into(),
                    name: "Speed".into(),
                    description: None,
                    category: None,
                    kind: OptionKind::Select {
                        value: "standard".into(),
                        choices: vec![choice("standard", "Standard"), choice("fast", "Fast")],
                    },
                },
                HarnessOption {
                    id: "verbose".into(),
                    name: "Verbose".into(),
                    description: None,
                    category: None,
                    kind: OptionKind::Boolean { value: false },
                },
            ],
            commands: Vec::new(),
            probe_state: HarnessProbeState::NeedsAuth {
                message: "sign in first".into(),
            },
            capabilities: HarnessCapabilities::default(),
            model_thinking,
        };
        let mut out = Vec::new();
        harness.write_text(&mut out).expect("render harness");
        let text = String::from_utf8(out).expect("UTF-8");
        assert!(text.contains("echo             Echo (default)"), "{text}");
        assert!(text.contains("state: needs_auth: sign in first"), "{text}");
        assert!(
            text.contains("echo (Echo) (default)  thinking: unsupported"),
            "{text}"
        );
        assert!(
            text.contains("deep (Deep)  thinking: low (Low), high (High)"),
            "{text}"
        );
        assert!(text.contains("speed Speed: standard"), "{text}");
        assert!(text.contains("fast (Fast)"), "{text}");
        assert!(text.contains("verbose Verbose: false (boolean)"), "{text}");
        assert!(!text.contains("mode Access"), "{text}");
    }

    #[test]
    fn harness_model_option_prefers_category_over_fallback_id() {
        let choice = |value: &str| OptionChoice {
            value: value.into(),
            name: value.into(),
            description: None,
            group: None,
        };
        let harness = HarnessInfo {
            id: "echo".into(),
            name: "Echo".into(),
            default: true,
            options: vec![
                HarnessOption {
                    id: "model".into(),
                    name: "Fallback Model".into(),
                    description: None,
                    category: None,
                    kind: OptionKind::Select {
                        value: "fallback".into(),
                        choices: vec![choice("fallback")],
                    },
                },
                HarnessOption {
                    id: "canonical".into(),
                    name: "Canonical Model".into(),
                    description: None,
                    category: Some(OptionCategory::Model),
                    kind: OptionKind::Select {
                        value: "canonical".into(),
                        choices: vec![choice("canonical")],
                    },
                },
            ],
            commands: Vec::new(),
            probe_state: HarnessProbeState::Ready,
            capabilities: HarnessCapabilities::default(),
            model_thinking: BTreeMap::new(),
        };
        let mut out = Vec::new();
        harness.write_text(&mut out).expect("render harness");
        let text = String::from_utf8(out).expect("UTF-8");
        assert!(text.contains("canonical (default)"), "{text}");
        assert!(!text.contains("fallback"), "{text}");
    }

    #[test]
    fn entry_page_renders_entryless_terminal_turns_in_chronological_order() {
        let thread_id = ThreadId::new();
        let turn = |seq: i64, status: TurnStatus, prompt: &str, error: Option<&str>| TurnSummary {
            id: TurnId::new(),
            thread_id: thread_id.clone(),
            seq,
            status,
            prompt: Prompt {
                text: prompt.into(),
                attachments: Vec::new(),
            },
            origin: TurnOrigin::User,
            error: error.map(str::to_owned),
            usage: None,
            created_at: 1_000 + seq,
            ended_at: status.is_terminal().then_some(2_000 + seq),
        };
        let entry = |seq: i64, turn: &TurnSummary, text: &str| Entry {
            seq,
            id: EntryId::new(),
            thread_id: thread_id.clone(),
            turn_id: Some(turn.id.clone()),
            data: EntryData::Text { text: text.into() },
            created_at: 1_000 + seq,
        };
        let first = turn(1, TurnStatus::Completed, "one", None);
        let failed = turn(2, TurnStatus::Failed, "failed prompt", Some("boom"));
        let interrupted = turn(3, TurnStatus::Interrupted, "interrupted prompt", None);
        let last = turn(4, TurnStatus::Completed, "four", None);
        let empty_completed = turn(5, TurnStatus::Completed, "empty", None);
        let entries = vec![
            entry(1, &first, "answer one"),
            entry(2, &last, "answer four"),
        ];
        let page = EntryPage {
            entries,
            turns: vec![last, first, failed, interrupted, empty_completed],
            has_more: false,
        };
        let mut out = Vec::new();
        write_entry_page(&page, &mut out).expect("render page");
        let text = String::from_utf8(out).expect("UTF-8");
        assert_eq!(
            text,
            "answer one\n> failed prompt\n[failed] boom\n> interrupted prompt\n[interrupted]\nanswer four\n"
        );
    }

    #[test]
    fn entry_page_reports_terminal_status_even_when_entries_exist() {
        let thread_id = ThreadId::new();
        let turn_id = TurnId::new();
        let summary = TurnSummary {
            id: turn_id.clone(),
            thread_id: thread_id.clone(),
            seq: 1,
            status: TurnStatus::Failed,
            prompt: Prompt {
                text: "failed prompt".into(),
                attachments: Vec::new(),
            },
            origin: TurnOrigin::User,
            error: Some("tool exploded".into()),
            usage: None,
            created_at: 1,
            ended_at: Some(2),
        };
        let entries = vec![
            Entry {
                seq: 1,
                id: EntryId::new(),
                thread_id: thread_id.clone(),
                turn_id: Some(turn_id.clone()),
                data: EntryData::Prompt {
                    text: "failed prompt".into(),
                    attachments: Vec::new(),
                    origin: TurnOrigin::User,
                },
                created_at: 1,
            },
            Entry {
                seq: 2,
                id: EntryId::new(),
                thread_id,
                turn_id: Some(turn_id),
                data: EntryData::Text {
                    text: "partial answer".into(),
                },
                created_at: 2,
            },
        ];
        let page = EntryPage {
            entries,
            turns: vec![summary],
            has_more: false,
        };
        let mut out = Vec::new();
        write_entry_page(&page, &mut out).expect("render page");
        let text = String::from_utf8(out).expect("UTF-8");
        assert_eq!(
            text,
            "> failed prompt\npartial answer\n[failed] tool exploded\n"
        );
    }
}
