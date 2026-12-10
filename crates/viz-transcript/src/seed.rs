//! Bounded context for handing a thread to a new harness session.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use viz_protocol::{Body, CompactionStatus, Entry, EntryData, EntryId, PlanContent, ToolCall};

use crate::{present::describe_tool, tool::tool_status};

/// Earlier conversation rendered for a new harness session, and which
/// entries it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seed {
    /// The rendered block, at most the budget (and `Seed::MAX_BYTES`) in
    /// bytes.
    pub text: String,
    /// The completed compaction entry whose summary opens the seed; entries at
    /// or before it are covered by that summary.
    pub floor: Option<EntryId>,
    /// The eligible entries after the floor rendered in full, oldest first.
    pub included: Vec<EntryId>,
    /// The eligible entries after the floor that did not fit.
    pub omitted: Option<EntryRange>,
}

/// An inclusive range of entries, oldest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryRange {
    pub oldest: EntryId,
    pub newest: EntryId,
}

/// The latest completed compaction: its summary stands for every entry up to
/// and including it.
struct Floor<'a> {
    index: usize,
    id: EntryId,
    summary: &'a str,
}

struct Item<'a> {
    id: EntryId,
    provenance: String,
    body: Cow<'a, str>,
}

impl Item<'_> {
    fn len(&self) -> usize {
        self.provenance.len() + self.body.len() + 1
    }
}

impl Seed {
    /// The most a seed may take, whatever budget the caller allows.
    pub const MAX_BYTES: usize = 64 * 1024;

    /// Renders `entries`, the thread's history oldest first, within `budget`
    /// bytes: the latest compaction summary, then the newest entries that fit.
    #[must_use]
    pub fn render(reason: &str, entries: &[Entry], budget: usize) -> Self {
        render(reason, entries, budget.min(Self::MAX_BYTES))
    }
}

fn render(reason: &str, entries: &[Entry], budget: usize) -> Seed {
    let floor = Floor::latest(entries);
    let summary = floor.as_ref().map_or_else(String::new, |floor| {
        format!("\n[compaction entry={}]\n{}\n", floor.id, floor.summary)
    });
    let entries = &entries[floor.as_ref().map_or(0, |floor| floor.index + 1)..];
    let updates: HashMap<_, _> = entries
        .iter()
        .filter_map(|entry| {
            if let EntryData::ToolUpdate { entry, record } = &entry.data {
                Some((*entry, record.as_ref()))
            } else {
                None
            }
        })
        .collect();
    let items: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let (role, body) = item_body(entry, &updates)?;
            let id = entry.id;
            Some(Item {
                id,
                provenance: format!("\n[{role} entry={id}]\n"),
                body,
            })
        })
        .collect();

    let header =
        format!("Context from earlier sessions. This is not a new request.\nReason: {reason}\n");
    let used = header.len() + summary.len();
    let included_start = suffix_start(&items, used, budget);
    let (excluded, included) = items.split_at(included_start);
    let omitted = omitted_range(excluded);
    let mut text = header;
    text.push_str(&omission_notice(omitted));
    text.push_str(&summary);
    text.truncate(text.floor_char_boundary(budget));
    for item in included {
        text.push_str(&item.provenance);
        text.push_str(&item.body);
        text.push('\n');
    }
    Seed {
        text,
        floor: floor.map(|floor| floor.id),
        included: included.iter().map(|item| item.id).collect(),
        omitted,
    }
}

impl<'a> Floor<'a> {
    fn latest(entries: &'a [Entry]) -> Option<Self> {
        entries.iter().enumerate().rev().find_map(|(index, entry)| {
            if let EntryData::Transcript(transcript) = &entry.data
                && let Body::Compaction(compaction) = &transcript.body
                && compaction.status == CompactionStatus::Completed
            {
                Some(Floor {
                    index,
                    id: entry.id,
                    summary: compaction.summary.as_str(),
                })
            } else {
                None
            }
        })
    }
}

fn suffix_start(items: &[Item<'_>], mut used: usize, budget: usize) -> usize {
    // A seed that fits in full needs no space for an omission notice.
    if used + items.iter().map(Item::len).sum::<usize>() <= budget {
        return 0;
    }
    for (index, item) in items.iter().enumerate().rev() {
        let notice = omission_notice(omitted_range(&items[..index]));
        if used + item.len() + notice.len() > budget {
            return index + 1;
        }
        used += item.len();
    }
    0
}

fn omitted_range(items: &[Item<'_>]) -> Option<EntryRange> {
    Some(EntryRange {
        oldest: items.first()?.id,
        newest: items.last()?.id,
    })
}

fn omission_notice(omitted: Option<EntryRange>) -> String {
    omitted.map_or_else(String::new, |EntryRange { oldest, newest }| {
        format!("Omitted entries {oldest} through {newest}. Page thread history for this range.\n")
    })
}

fn item_body<'a>(
    entry: &'a Entry,
    updates: &HashMap<EntryId, &'a ToolCall>,
) -> Option<(&'static str, Cow<'a, str>)> {
    let (role, text) = match &entry.data {
        EntryData::Prompt { prompt } => ("user", Cow::Borrowed(prompt.text.as_str())),
        EntryData::Run(run) => ("run error", Cow::Borrowed(run.error.as_deref()?)),
        EntryData::TaskResult { text, .. } => ("task result", Cow::Borrowed(text.as_str())),
        EntryData::Transcript(transcript) => match &transcript.body {
            Body::Text(segment) => ("assistant", Cow::Borrowed(segment.text.as_str())),
            Body::Tool(record) => {
                let record = updates.get(&entry.id).copied().unwrap_or(record);
                ("tool", Cow::Owned(tool_body(record)))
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

#[cfg(test)]
mod tests;
