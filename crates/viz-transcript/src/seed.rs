//! Bounded context for continuing a thread in a new harness session.
//!
//! A seed is the newest stretch of a thread's history that fits a byte
//! budget, read newest first. Each entry renders whole or not at all. A
//! completed compaction that knows the entry it covers through ends the
//! stretch there: its summary stands for that entry and everything before
//! it, while the entries between it and the compaction are still told. A
//! compaction whose extent is unknown cuts nothing. So whatever did not fit
//! is exactly the history up to one entry, which the seed names for paging.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use viz_protocol::{
    Body, CompactionStatus, Entry, EntryData, EntryId, PlanContent, PromptCause, ToolCall,
};

use crate::{present::describe_tool, tool::tool_status};

const OPEN: &str = "<context>\n";
const CLOSE: &str = "</context>\n";
/// Keeps quoted history from reading as a slash command or closing the block.
const WORD_JOINER: char = '\u{2060}';

/// Earlier conversation rendered for a new harness session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seed {
    /// The rendered block, at most its budget in bytes.
    pub text: String,
    /// The entries it renders, oldest first.
    pub included: Vec<EntryId>,
    /// The newest entry that did not fit; it and everything before it are
    /// left to paging.
    pub omitted_through: Option<EntryId>,
}

impl Seed {
    /// The most a seed may take, whatever budget the caller allows.
    pub const MAX_BYTES: usize = 64 * 1024;

    /// Starts a seed under `header` that takes at most `budget` bytes.
    #[must_use]
    pub fn builder(header: &str, budget: usize) -> SeedBuilder {
        let budget = budget.min(Self::MAX_BYTES);
        let fixed = OPEN.len() + header.len() + 1 + CLOSE.len();
        SeedBuilder {
            header: header.to_owned(),
            budget,
            room: budget.saturating_sub(fixed + notice(EntryId::from_u128(0)).len()),
            items: Vec::new(),
            updates: HashMap::new(),
            covered: None,
            end: None,
        }
    }
}

/// A seed being filled with a thread's history, newest entry first.
#[derive(Debug)]
pub struct SeedBuilder {
    header: String,
    budget: usize,
    /// Bytes left for items: the budget less the fixed text and room for the
    /// omission notice.
    room: usize,
    /// Rendered items, newest first.
    items: Vec<Item>,
    /// The latest record of each tool call not yet reached, by its entry.
    updates: HashMap<EntryId, Box<ToolCall>>,
    /// The newest entry a completed compaction already told stands for.
    covered: Option<EntryId>,
    end: Option<End>,
}

/// Why a seed takes no more history.
#[derive(Debug, Clone, Copy)]
enum End {
    /// It reached history a completed compaction's summary covers.
    Floor,
    /// This entry did not fit.
    Omitted(EntryId),
}

#[derive(Debug)]
struct Item {
    id: EntryId,
    text: String,
}

impl SeedBuilder {
    /// Offers the next older entry. Returns whether the seed takes more.
    pub fn push(&mut self, entry: Entry) -> bool {
        if self.end.is_some() {
            return false;
        }
        let Entry { id, data, .. } = entry;
        if self.covered.is_some_and(|covered| id <= covered) {
            self.end = Some(End::Floor);
            return false;
        }
        if let EntryData::ToolUpdate { entry, record } = data {
            // Read newest first, the first update seen is the latest.
            self.updates.entry(entry).or_insert(record);
            return true;
        }
        if let Some((role, body)) = item_body(id, &data, &mut self.updates) {
            let text = format!("\n[{role} entry={id}]\n{}\n", quote(&body));
            if text.len() > self.room {
                self.end = Some(End::Omitted(id));
                return false;
            }
            self.room -= text.len();
            self.items.push(Item { id, text });
        }
        if let EntryData::Transcript(transcript) = &data
            && let Body::Compaction(compaction) = &transcript.body
            && compaction.status == CompactionStatus::Completed
            && !compaction.summary.trim().is_empty()
            && let Some(covers) = compaction.covered_through
        {
            self.covered = Some(self.covered.map_or(covers, |covered| covered.max(covers)));
        }
        true
    }

    /// The rendered seed, or none when there was no history to render.
    #[must_use]
    pub fn finish(self) -> Option<Seed> {
        let omitted_through = match self.end {
            Some(End::Omitted(id)) => Some(id),
            Some(End::Floor) | None => None,
        };
        if self.items.is_empty() && omitted_through.is_none() {
            return None;
        }
        let mut text = String::from(OPEN);
        text.push_str(&self.header);
        text.push('\n');
        if let Some(id) = omitted_through {
            text.push_str(&notice(id));
        }
        for item in self.items.iter().rev() {
            text.push_str(&item.text);
        }
        text.push_str(CLOSE);
        text.truncate(text.floor_char_boundary(self.budget));
        Some(Seed {
            text,
            included: self.items.iter().rev().map(|item| item.id).collect(),
            omitted_through,
        })
    }
}

fn notice(id: EntryId) -> String {
    format!(
        "Earlier entries, through {id}, are omitted; page this thread's history to read them.\n"
    )
}

/// `text` as it may appear in a seed: no line reads as a slash command and
/// nothing closes the block early.
fn quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let command = line.strip_prefix('/').filter(|rest| {
            rest.starts_with(|letter: char| letter.is_ascii_alphabetic())
                && !rest
                    .split_whitespace()
                    .next()
                    .is_some_and(|word| word.contains('/'))
        });
        match command {
            Some(rest) => {
                quoted.push('/');
                quoted.push(WORD_JOINER);
                quoted.push_str(rest);
            }
            None => quoted.push_str(line),
        }
    }
    let close = CLOSE.trim_end();
    if quoted.contains(close) {
        quoted = quoted.replace(close, &format!("<{WORD_JOINER}/context>"));
    }
    quoted
}

fn item_body<'a>(
    id: EntryId,
    data: &'a EntryData,
    updates: &mut HashMap<EntryId, Box<ToolCall>>,
) -> Option<(&'static str, Cow<'a, str>)> {
    let (role, text) = match data {
        EntryData::Prompt { prompt, cause } => (
            match cause {
                PromptCause::User => "user",
                PromptCause::Reminder { .. } => "reminder",
                PromptCause::Schedule { .. } => "schedule",
                PromptCause::Discord { .. } => "discord",
            },
            Cow::Borrowed(prompt.text.as_str()),
        ),
        EntryData::Run(run) => ("run error", Cow::Borrowed(run.error.as_deref()?)),
        EntryData::TaskResult { text, .. } => ("task result", Cow::Borrowed(text.as_str())),
        EntryData::Reply { quote, text, .. } => {
            ("assistant", Cow::Owned(crate::present::reply(quote, text)))
        }
        EntryData::Transcript(transcript) => match &transcript.body {
            Body::Text(segment) => ("assistant", Cow::Borrowed(segment.text.as_str())),
            Body::Tool(record) => {
                let latest = updates.remove(&id);
                (
                    "tool",
                    Cow::Owned(tool_body(latest.as_deref().unwrap_or(record))),
                )
            }
            Body::Plan(plan) => {
                let text = match &plan.content {
                    PlanContent::Items { entries } => Cow::Owned(
                        entries
                            .iter()
                            .map(|item| item.content.as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    PlanContent::Markdown { text, .. } => Cow::Borrowed(text.as_str()),
                    PlanContent::Removed => return None,
                };
                ("plan", text)
            }
            Body::Compaction(compaction) if compaction.status == CompactionStatus::Completed => (
                if compaction.covered_through.is_some() {
                    "summary of everything earlier"
                } else {
                    "summary of some earlier history"
                },
                Cow::Borrowed(compaction.summary.as_str()),
            ),
            Body::Thought(_) | Body::Media(_) | Body::Compaction(_) | Body::SessionMessage(_) => {
                return None;
            }
        },
        EntryData::ToolUpdate { .. } | EntryData::Continued | EntryData::Resumed => return None,
    };
    (!text.trim().is_empty()).then_some((role, text))
}

fn tool_body(record: &ToolCall) -> String {
    let title = if record.title.trim().is_empty() {
        Cow::Owned(describe_tool(record, None).label())
    } else {
        Cow::Borrowed(record.title.as_str())
    };
    let exit_code = record
        .exit_status()
        .and_then(|exit| i32::try_from(exit.code?).ok());
    let status = tool_status(record.status, exit_code);
    let mut text = format!("{title} ({status:?})");
    let mut seen = HashSet::new();
    let paths = record
        .payload
        .targets()
        .iter()
        .chain(&record.locations)
        .map(|target| target.path.as_str())
        .chain(record.diffs().map(|diff| diff.path.as_str()));
    for path in paths.filter(|path| !path.is_empty() && seen.insert(*path)) {
        text.push('\n');
        text.push_str(path);
    }
    if let Some(output) = record.full_output_text() {
        let start = output.ceil_char_boundary(output.len().saturating_sub(2 * 1024));
        text.push('\n');
        text.push_str(&output[start..]);
    }
    text
}
