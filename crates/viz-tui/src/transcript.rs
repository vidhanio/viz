use ratatui::text::Line;
use viz_client::protocol::{
    Entry, EntryData, EntryId, EntryPage, LiveDelta, LiveTurn, SubagentInfo, UsageCost, limits,
};
use viz_transcript::Transcript as ClientTranscript;

use super::{
    render,
    terminal::{RenderedRow, encode_rows},
    wrap,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HydrateRequest {
    pub entry: EntryId,
}

#[derive(Debug, Default)]
pub struct Ingested {
    pub prompt_committed: bool,
    pub last_answer: Option<String>,
    pub cost: Option<UsageCost>,
    pub hydrate: Vec<HydrateRequest>,
    pub older: Option<EntryId>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum History {
    #[default]
    Unknown,
    Loading(EntryId),
    Complete,
}

#[derive(Debug)]
struct Note {
    after: Option<String>,
    lines: Vec<Line<'static>>,
}

#[derive(Debug)]
struct CachedRows {
    revision: u64,
    width: u16,
    options: render::Options,
    cwd: Option<String>,
    subagents: Option<Vec<SubagentInfo>>,
    rows: Vec<RenderedRow>,
}

#[derive(Clone, Copy)]
pub struct RenderContext<'a> {
    pub cwd: Option<&'a str>,
    pub subagents: &'a [SubagentInfo],
}

#[derive(Clone, Copy)]
pub enum Render<'a> {
    Committed,
    Live(Option<&'a str>),
}

#[derive(Debug, Default)]
pub struct Transcript {
    core: ClientTranscript,
    notes: Vec<Note>,
    rendered: std::collections::HashMap<String, CachedRows>,
    requested_hydrates: std::collections::HashMap<EntryId, u64>,
    history: History,
    older: Vec<Entry>,
}

impl Transcript {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn push_note(&mut self, lines: Vec<Line<'static>>) {
        if lines.is_empty() {
            return;
        }
        let after = self.core.items.last().map(|item| item.key().to_owned());
        self.notes.push(Note { after, lines });
    }

    /// Replaces the transcript with a fresh thread baseline.
    pub fn baseline(&mut self, page: EntryPage, live: Option<&LiveTurn>) -> Ingested {
        self.core = ClientTranscript::default();
        self.requested_hydrates.clear();
        self.older.clear();
        let mut ingested = self.append(page.entries);
        self.core.sync_acp(live);
        self.history = page.before.map_or(History::Complete, History::Loading);
        ingested.older = page.before;
        ingested
    }

    pub fn older(&mut self, cursor: EntryId, page: EntryPage) -> Ingested {
        let mut ingested = Ingested::default();
        if self.history != History::Loading(cursor) {
            return ingested;
        }
        let mut entries = page.entries;
        entries.retain(|entry| !self.core.has_entry(entry.id));
        entries.append(&mut self.older);
        self.older = entries;
        if let Some(before) = page.before {
            self.history = History::Loading(before);
            ingested.older = Some(before);
            return ingested;
        }
        self.history = History::Complete;
        let combined = EntryPage {
            entries: std::mem::take(&mut self.older),
            before: None,
            after: None,
        };
        self.core.prepend(&combined);
        self.collect_auto_hydrates(&mut ingested);
        ingested
    }

    pub fn append(&mut self, entries: impl IntoIterator<Item = Entry>) -> Ingested {
        let mut ingested = Ingested::default();
        let batch: Vec<Entry> = entries
            .into_iter()
            .filter(|entry| entry.rev > 0 || !self.core.has_entry(entry.id))
            .collect();
        for entry in &batch {
            if self.core.has_entry(entry.id) {
                continue;
            }
            if matches!(entry.data, EntryData::Prompt { .. }) {
                ingested.prompt_committed = true;
            }
            if let EntryData::Run(end) = &entry.data
                && let Some(cost) = end.usage.as_ref().and_then(|usage| usage.cost.clone())
            {
                ingested.cost = Some(cost);
            }
        }
        if !batch.is_empty() {
            let had_answer = batch.iter().any(|entry| {
                matches!(&entry.data, EntryData::Run(end) if end.answer.is_some())
                    || matches!(
                        &entry.data,
                        EntryData::Transcript(transcript)
                            if matches!(transcript.body, viz_client::protocol::Body::Text(_))
                    )
            });
            self.core.append(batch.iter());
            if had_answer {
                ingested.last_answer = self.core.last_answer().map(str::to_owned);
            }
            self.collect_auto_hydrates(&mut ingested);
        }
        ingested
    }

    fn collect_auto_hydrates(&mut self, ingested: &mut Ingested) {
        for (entry_id, size) in self.core.partial_entries() {
            let revision = self.core.entry_revision(entry_id).unwrap_or(0);
            if size <= limits::AUTO_HYDRATE_ENTRY_BYTES
                && self.requested_hydrates.insert(entry_id, revision) != Some(revision)
            {
                ingested.hydrate.push(HydrateRequest { entry: entry_id });
            }
        }
    }

    pub fn hydrate(&mut self, entry_id: EntryId, rev: u64, data: EntryData) -> Option<String> {
        if self.core.apply_hydration(entry_id, rev, data) {
            self.core.last_answer().map(str::to_owned)
        } else {
            None
        }
    }

    pub fn live(&mut self, delta: LiveDelta) {
        self.core.apply_live_delta(delta);
    }

    pub fn running_tool(&self) -> Option<&str> {
        self.core.running_tool()
    }

    pub fn render_rows(
        &mut self,
        width: u16,
        options: render::Options,
        context: RenderContext<'_>,
        view: Render<'_>,
    ) -> Vec<RenderedRow> {
        let include_live = matches!(view, Render::Live(_));
        let mut out = Vec::new();
        push_notes(&mut out, &self.notes, None, width);
        let history_len = if include_live {
            self.core.displayed_history().len()
        } else {
            self.core.items.len()
        };
        for index in 0..history_len {
            let item = &self.core.items[index];
            let key = item.key().to_owned();
            let revision = self.core.item_rev(index);
            let uses_subagents = item_uses_subagents(item);
            let cached = self.rendered.get(&key).is_some_and(|cached| {
                cached.revision == revision
                    && cached.width == width
                    && cached.options == options
                    && cached.cwd.as_deref() == context.cwd
                    && (!uses_subagents || cached.subagents.as_deref() == Some(context.subagents))
            });
            if cached {
                push_rows(&mut out, &self.rendered[&key].rows);
            } else {
                let mut lines = render::item(item, options, context.cwd, context.subagents, width);
                lines.extend(render::reactions(&self.core, item));
                let rows = encode_rows(&wrap::lines(&lines, width), width);
                push_rows(&mut out, &rows);
                self.rendered.insert(
                    key.clone(),
                    CachedRows {
                        revision,
                        width,
                        options,
                        cwd: context.cwd.map(str::to_owned),
                        subagents: uses_subagents.then(|| context.subagents.to_vec()),
                        rows,
                    },
                );
            }
            push_notes(&mut out, &self.notes, Some(&key), width);
        }
        if include_live && history_len < self.core.items.len() {
            let hidden = self.core.items[history_len].key();
            push_notes(&mut out, &self.notes, Some(hidden), width);
        }
        if let Render::Live(pending_prompt) = view {
            if let Some(prompt) = pending_prompt {
                push_lines(&mut out, &render::prompt_lines(prompt), width);
            }
            for item in &self.core.acp_partial {
                let lines = render::item(item, options, context.cwd, context.subagents, width);
                push_lines(&mut out, &lines, width);
            }
        }
        out
    }
}

fn item_uses_subagents(item: &viz_transcript::TimelineItem) -> bool {
    match item {
        viz_transcript::TimelineItem::SessionMessage(_) => true,
        viz_transcript::TimelineItem::Tool(tool) => tool.record.sessions().next().is_some(),
        viz_transcript::TimelineItem::User(_)
        | viz_transcript::TimelineItem::Text { .. }
        | viz_transcript::TimelineItem::Thinking { .. }
        | viz_transcript::TimelineItem::Plan(_)
        | viz_transcript::TimelineItem::Compaction(_)
        | viz_transcript::TimelineItem::Media(_)
        | viz_transcript::TimelineItem::Continued { .. }
        | viz_transcript::TimelineItem::TurnStatus { .. }
        | viz_transcript::TimelineItem::TaskResult(_)
        | viz_transcript::TimelineItem::Notice { .. }
        | viz_transcript::TimelineItem::TurnEnd(_) => false,
    }
}

fn push_notes(out: &mut Vec<RenderedRow>, notes: &[Note], after: Option<&str>, width: u16) {
    for note in notes.iter().filter(|note| note.after.as_deref() == after) {
        push_lines(out, &note.lines, width);
    }
}

fn push_lines(out: &mut Vec<RenderedRow>, lines: &[Line<'_>], width: u16) {
    if lines.is_empty() {
        return;
    }
    let rows = encode_rows(&wrap::lines(lines, width), width);
    push_rows(out, &rows);
}

fn push_rows(out: &mut Vec<RenderedRow>, rows: &[RenderedRow]) {
    if rows.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(RenderedRow::blank());
    }
    out.extend_from_slice(rows);
}
