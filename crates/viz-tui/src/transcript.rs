//! The current thread's full transcript, TUI-local notes, and live tail.
//!
//! Protocol folding (4 KiB text/thought coalescing, live-prefix merging,
//! `ToolUpdate` + orphan adoption, `Plan` and `Compaction` deduplication,
//! anchored pagination, and hydration) is owned by
//! [`viz_transcript::Transcript`]. This module layers TUI-local notes
//! (`/diff`, `/session`, banners), eager history buffering, OSC 133 marks, and
//! per-item wrapped ANSI row caches on top.

use std::collections::HashMap;

use ratatui::text::Line;
use viz_client::protocol::{
    Entry, EntryData, EntryId, EntryPage, LiveDelta, LiveTurn, UsageCost, limits,
};
use viz_transcript::{TimelineItem, Transcript as ClientTranscript};

use super::{
    render,
    terminal::{RenderedRow, encode_rows},
    wrap,
};

/// A trimmed entry whose full payload should be fetched asynchronously.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HydrateRequest {
    pub entry: EntryId,
}

/// Side effects discovered while ingesting committed entries.
#[derive(Debug, Default)]
pub struct Ingested {
    /// A new user prompt entry was committed.
    pub prompt_committed: bool,
    /// The latest assistant text or run answer seen in this batch.
    pub last_answer: Option<String>,
    /// The latest run cost seen in this batch.
    pub cost: Option<UsageCost>,
    /// Trimmed entries small enough to hydrate automatically.
    pub hydrate: Vec<HydrateRequest>,
    /// Older history to fetch: the page before this entry.
    pub older: Option<EntryId>,
}

/// How much of the thread's history before the watch baseline is loaded.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum History {
    /// No baseline yet.
    #[default]
    Unknown,
    /// Fetching the page before this entry.
    Loading(EntryId),
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryCacheKey {
    width: u16,
    options: render::Options,
    cwd_generation: u64,
}

#[derive(Debug)]
struct ItemCache {
    rev: u64,
    key: EntryCacheKey,
    rows: Vec<RenderedRow>,
}

#[derive(Debug)]
struct NoteCache {
    width: u16,
    rows: Vec<RenderedRow>,
}

/// A TUI-local note anchored immediately after the committed item keyed by
/// `after_key`, or before all committed items when `None` (e.g. startup
/// banner).
#[derive(Debug)]
struct AnchoredNote {
    after_key: Option<String>,
    lines: Vec<Line<'static>>,
    cache: Option<NoteCache>,
}

/// The full document above the live chrome: folded committed items, TUI-local
/// notes, and the running turn's live tail.
#[derive(Debug, Default)]
pub struct Transcript {
    core: ClientTranscript,
    notes: Vec<AnchoredNote>,
    caches: HashMap<String, ItemCache>,
    requested_hydrates: HashMap<EntryId, u64>,
    history: History,
    /// Older pages fetched so far, oldest first. They splice once the oldest
    /// arrives so the terminal redraws its scrollback once rather than per
    /// page.
    older: Vec<Entry>,
}

impl Transcript {
    /// Starts over for another thread.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Appends a TUI-local block (notice, `/diff`, `/session`, banner, etc.),
    /// anchored after the latest committed item currently in the transcript.
    pub fn push_note(&mut self, lines: Vec<Line<'static>>) {
        if lines.is_empty() {
            return;
        }
        let after_key = self.core.items.last().map(|item| item.key().to_owned());
        self.notes.push(AnchoredNote {
            after_key,
            lines,
            cache: None,
        });
    }

    /// Accepts a watch baseline (initial snapshot or resync after reconnect),
    /// merging new entries and tool updates without discarding hydrated
    /// payloads or interleaved TUI-local notes. The first baseline, or one
    /// arriving while older history was loading, asks for the page before it.
    pub fn baseline(
        &mut self,
        page: EntryPage,
        live: Option<&LiveTurn>,
        resumed: bool,
    ) -> Ingested {
        if !resumed {
            self.core = ClientTranscript::default();
            self.caches.clear();
            self.requested_hydrates.clear();
            self.history = History::Unknown;
            self.older.clear();
        }
        let mut ingested = self.append(page.entries);
        self.core.sync_acp(live);
        match self.history {
            History::Unknown => {
                self.history = page.before.map_or(History::Complete, History::Loading);
                ingested.older = page.before;
            }
            History::Loading(cursor) => ingested.older = Some(cursor),
            History::Complete => {}
        }
        ingested
    }

    /// Accepts the page before `cursor`, asking for the next older one until
    /// the thread's start, then splices all of it before the loaded window in
    /// one step.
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

    /// Accepts newly committed entries and folds them into the canonical
    /// transcript.
    pub fn append(&mut self, entries: impl IntoIterator<Item = Entry>) -> Ingested {
        let mut ingested = Ingested::default();
        let batch: Vec<Entry> = entries
            .into_iter()
            .filter(|entry| entry.rev > 0 || !self.core.has_entry(entry.id))
            .collect();
        for entry in &batch {
            match &entry.data {
                EntryData::Prompt { .. } => ingested.prompt_committed = true,
                EntryData::Run(end) => {
                    if let Some(cost) = end.usage.as_ref().and_then(|usage| usage.cost.clone()) {
                        ingested.cost = Some(cost);
                    }
                }
                _ => {}
            }
        }
        if !batch.is_empty() {
            let had_answer = batch.iter().any(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Run(end) if end.answer.is_some()
                ) || matches!(
                    &entry.data,
                    EntryData::Transcript(t) if matches!(t.body, viz_client::protocol::Body::Text(_))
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
            if needs_auto_hydrate(Some(size))
                && self.requested_hydrates.insert(entry_id, revision) != Some(revision)
            {
                ingested.hydrate.push(HydrateRequest { entry: entry_id });
            }
        }
    }

    /// Replaces a stored entry with its hydrated full content in place,
    /// returning any newly complete answer text.
    pub fn hydrate(&mut self, entry_id: EntryId, rev: u64, data: EntryData) -> Option<String> {
        if self.core.apply_hydration(entry_id, rev, data) {
            self.core.last_answer().map(str::to_owned)
        } else {
            None
        }
    }

    /// Accepts a change to the live tail.
    pub fn live(&mut self, delta: LiveDelta) {
        self.core.apply_live_delta(delta);
    }

    /// The newest unsettled tool call in the current turn, for status text.
    pub fn running_tool(&self) -> Option<&str> {
        self.core.running_tool()
    }

    /// Renders all stored items (plus optional `pending_prompt` and live tail)
    /// into wrapped, ANSI-encoded rows, using per-item caches for unchanged
    /// entries.
    pub fn render_rows(
        &mut self,
        width: u16,
        options: render::Options,
        cwd: Option<&str>,
        cwd_generation: u64,
        pending_prompt: Option<&str>,
        include_live: bool,
    ) -> Vec<RenderedRow> {
        let mut out = Vec::new();
        let cache_key = EntryCacheKey {
            width,
            options,
            cwd_generation,
        };

        // Notes anchored before any committed item (e.g. startup banner).
        render_notes(&mut self.notes, None, width, &mut out);

        let history_len = if include_live {
            self.core.displayed_history().len()
        } else {
            self.core.items.len()
        };

        for index in 0..history_len {
            let item = &self.core.items[index];
            let item_key = item.key().to_owned();
            let item_rev = self.core.item_rev(index);
            let cached = self
                .caches
                .get(&item_key)
                .is_some_and(|cache| cache.rev == item_rev && cache.key == cache_key);
            if !cached {
                let lines = render::item(item, options, cwd, width);
                let wrapped = wrap::lines(&lines, width);
                let mut rows = encode_rows(&wrapped, width);
                match item {
                    TimelineItem::User(_) => {
                        if let Some(first) = rows.first_mut() {
                            first.marks.prompt_start = true;
                        }
                        if let Some(last) = rows.last_mut() {
                            last.marks.output_start = true;
                        }
                    }
                    TimelineItem::Notice { .. } | TimelineItem::TurnStatus { .. } => {
                        if let Some(last) = rows.last_mut() {
                            last.marks.turn_end = true;
                        }
                    }
                    _ => {}
                }
                self.caches.insert(
                    item_key.clone(),
                    ItemCache {
                        rev: item_rev,
                        key: cache_key,
                        rows,
                    },
                );
            }
            if let Some(cache) = self.caches.get(&item_key) {
                if cache.rows.is_empty() && matches!(item, TimelineItem::TurnEnd(_)) {
                    if let Some(last) = out.last_mut() {
                        last.marks.turn_end = true;
                    }
                } else {
                    push_block(&mut out, &cache.rows);
                }
            }
            render_notes(&mut self.notes, Some(&item_key), width, &mut out);
        }

        // If a trailing committed item was folded into the live tail, flush any
        // notes anchored to it right before the live tail renders.
        if include_live && history_len < self.core.items.len() {
            let hidden_key = self.core.items[history_len].key().to_owned();
            render_notes(&mut self.notes, Some(&hidden_key), width, &mut out);
        }

        if include_live {
            if let Some(prompt) = pending_prompt {
                let wrapped = wrap::lines(&render::prompt_lines(prompt), width);
                let rows = encode_rows(&wrapped, width);
                push_block(&mut out, &rows);
            }
            for item in &self.core.acp_partial {
                let rendered = render::item(item, options, cwd, width);
                let wrapped = wrap::lines(&rendered, width);
                let rows = encode_rows(&wrapped, width);
                push_block(&mut out, &rows);
            }
        }
        out
    }

    /// Plain-text rendering of stored items and notes, for unit tests.
    #[cfg(test)]
    pub fn plain_text(&self, options: render::Options, cwd: Option<&str>) -> String {
        let mut lines: Vec<String> = Vec::new();
        for note in self.notes.iter().filter(|n| n.after_key.is_none()) {
            lines.extend(note.lines.iter().map(ToString::to_string));
        }
        for item in &self.core.items {
            lines.extend(
                render::item(item, options, cwd, 80)
                    .iter()
                    .map(ToString::to_string),
            );
            for note in self
                .notes
                .iter()
                .filter(|n| n.after_key.as_deref() == Some(item.key()))
            {
                lines.extend(note.lines.iter().map(ToString::to_string));
            }
        }
        lines.join("\n")
    }
}

fn render_notes(
    notes: &mut [AnchoredNote],
    anchor: Option<&str>,
    width: u16,
    out: &mut Vec<RenderedRow>,
) {
    for note in notes {
        if note.after_key.as_deref() != anchor {
            continue;
        }
        let cached = note
            .cache
            .as_ref()
            .is_some_and(|cache| cache.width == width);
        if !cached {
            let wrapped = wrap::lines(&note.lines, width);
            note.cache = Some(NoteCache {
                width,
                rows: encode_rows(&wrapped, width),
            });
        }
        if let Some(cache) = &note.cache {
            push_block(out, &cache.rows);
        }
    }
}

fn push_block(out: &mut Vec<RenderedRow>, rows: &[RenderedRow]) {
    if rows.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(RenderedRow::blank());
    }
    out.extend_from_slice(rows);
}

fn needs_auto_hydrate(full: Option<u64>) -> bool {
    full.is_some_and(|size| size <= limits::AUTO_HYDRATE_ENTRY_BYTES)
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{
        Body, Prompt, RunEnd, Segment, ToolCall, ToolCallStatus, ToolPayload, TranscriptEntry,
    };

    use super::*;

    fn id(n: u128) -> EntryId {
        EntryId::from_u128(n)
    }

    fn entry(n: u128, data: EntryData) -> Entry {
        Entry {
            rev: 0,
            id: id(n),
            full: None,
            data,
        }
    }

    fn text(key: &str, order: u64, text: &str) -> TranscriptEntry {
        text_in_message(key, order, key, text)
    }

    fn text_in_message(key: &str, order: u64, message: &str, text: &str) -> TranscriptEntry {
        TranscriptEntry {
            key: key.into(),
            order,
            body: Body::Text(Segment {
                text: text.into(),
                message: message.into(),
                started_at: None,
                ended_at: None,
            }),
        }
    }

    fn tool(
        key: &str,
        order: u64,
        status: ToolCallStatus,
        output: Option<&str>,
    ) -> TranscriptEntry {
        TranscriptEntry {
            key: key.into(),
            order,
            body: Body::Tool(Box::new(ToolCall {
                payload: ToolPayload::Other { summary: None },
                id: key.into(),
                title: "tool".into(),
                name: None,
                kind: None,
                status,
                locations: Vec::new(),
                arguments: None,
                display_output: output.map(str::to_owned),
                raw_input: None,
                raw_output: None,
                content: Vec::new(),
                terminals: Vec::new(),
                started_at: None,
                ended_at: None,
                exit: None,
                review: None,
                meta: None,
            })),
        }
    }

    fn default_options() -> render::Options {
        render::Options {
            thinking: false,
            tools: false,
        }
    }

    #[test]
    fn tool_updates_mutate_earlier_entries_in_place() {
        let mut transcript = Transcript::default();
        transcript.append([
            entry(
                1,
                EntryData::Prompt {
                    prompt: Prompt::new("hi"),
                },
            ),
            entry(
                2,
                EntryData::Transcript(tool("t:0", 0, ToolCallStatus::InProgress, Some("part1"))),
            ),
            entry(3, EntryData::Transcript(text("t:1", 1, "after"))),
        ]);
        assert_eq!(transcript.running_tool(), Some("tool"));
        assert!(
            transcript
                .plain_text(default_options(), None)
                .contains("part1")
        );

        let mut update = entry(
            4,
            EntryData::ToolUpdate {
                entry: id(2),
                record: match tool("t:0", 0, ToolCallStatus::Completed, Some("done")).body {
                    Body::Tool(tool) => tool,
                    _ => unreachable!(),
                },
            },
        );
        update.full = Some(2_000);
        let ingested = transcript.append([update]);
        assert_eq!(ingested.hydrate, [HydrateRequest { entry: id(4) }]);
        assert_eq!(transcript.running_tool(), None);
        let rendered = transcript.plain_text(default_options(), None);
        assert!(rendered.contains("done"));
        assert!(rendered.contains("after"));
    }

    fn page(entries: Vec<Entry>, before: Option<EntryId>) -> EntryPage {
        EntryPage {
            entries,
            before,
            after: None,
        }
    }

    #[test]
    fn older_pages_join_once_before_the_first_entry() {
        let mut transcript = Transcript::default();
        transcript.push_note(vec![Line::from("banner")]);
        let ingested = transcript.baseline(
            page(
                vec![entry(5, EntryData::Transcript(text("t:5", 5, "newest")))],
                Some(id(5)),
            ),
            None,
            false,
        );
        assert_eq!(ingested.older, Some(id(5)));

        let ingested = transcript.older(
            id(5),
            page(
                vec![entry(3, EntryData::Transcript(text("t:3", 3, "middle")))],
                Some(id(3)),
            ),
        );
        assert_eq!(ingested.older, Some(id(3)));
        assert!(
            !transcript
                .plain_text(default_options(), None)
                .contains("middle"),
            "pages wait until the oldest arrives"
        );
        assert!(
            transcript
                .older(id(5), page(Vec::new(), None))
                .older
                .is_none(),
            "a stale cursor is ignored"
        );

        let ingested = transcript.older(
            id(3),
            page(
                vec![entry(1, EntryData::Transcript(text("t:1", 1, "oldest")))],
                None,
            ),
        );
        assert!(ingested.older.is_none());
        let rendered = transcript.plain_text(default_options(), None);
        let at = |needle| rendered.find(needle).expect(needle);
        assert!(at("banner") < at("oldest"));
        assert!(at("oldest") < at("middle"));
        assert!(at("middle") < at("newest"));

        let resync = transcript.baseline(page(Vec::new(), Some(id(5))), None, true);
        assert!(resync.older.is_none(), "complete history is not refetched");
    }

    #[test]
    fn baseline_preserves_notes_and_hydrated_entries() {
        let mut transcript = Transcript::default();
        let mut trimmed = entry(
            1,
            EntryData::Transcript(tool("t:0", 0, ToolCallStatus::Completed, Some("prefix"))),
        );
        trimmed.full = Some(2_000);
        let ingested = transcript.baseline(page(vec![trimmed.clone()], None), None, false);
        assert_eq!(ingested.hydrate.len(), 1);
        transcript.push_note(vec![Line::from("local note")]);
        transcript.hydrate(
            id(1),
            0,
            EntryData::Transcript(tool("t:0", 0, ToolCallStatus::Completed, Some("full body"))),
        );

        let second = entry(2, EntryData::Transcript(text("t:1", 1, "second")));
        let resync = transcript.baseline(page(vec![trimmed, second], None), None, true);
        assert!(
            resync.hydrate.is_empty(),
            "already-hydrated entry must not be re-fetched on resync"
        );
        let rendered = transcript.plain_text(default_options(), None);
        assert!(rendered.contains("full body"));
        assert!(rendered.contains("local note"));
        assert!(rendered.contains("second"));
    }

    #[test]
    fn turn_end_marks_last_row_when_run_end_is_silent() {
        let mut transcript = Transcript::default();
        transcript.append([
            entry(
                1,
                EntryData::Prompt {
                    prompt: Prompt::new("hi"),
                },
            ),
            entry(2, EntryData::Transcript(text("t:0", 0, "hello"))),
            entry(
                3,
                EntryData::Run(RunEnd {
                    stop_reason: None,
                    error: None,
                    error_kind: viz_client::protocol::RunErrorKind::General,
                    answer: None,
                    usage: None,
                }),
            ),
        ]);
        let rows = transcript.render_rows(40, default_options(), None, 0, None, true);
        assert!(rows[0].marks.prompt_start);
        assert!(rows[0].marks.output_start);
        assert!(rows.last().expect("at least one row").marks.turn_end);
    }

    #[test]
    fn live_entries_hide_once_committed() {
        let mut transcript = Transcript::default();
        transcript.live(LiveDelta {
            turn: Some("t".into()),
            upsert: vec![text("t:0", 0, "streaming")],
            append: Vec::new(),
            remove: Vec::new(),
        });
        let live_rows = transcript.render_rows(40, default_options(), None, 0, None, true);
        assert_eq!(live_rows.len(), 1);

        transcript.append([entry(1, EntryData::Transcript(text("t:0", 0, "streaming")))]);
        let committed_rows = transcript.render_rows(40, default_options(), None, 0, None, true);
        assert_eq!(
            committed_rows.len(),
            1,
            "committed entry must hide its live preview"
        );
    }

    #[test]
    fn split_table_segments_render_as_one_unbroken_table() {
        let mut transcript = Transcript::default();
        let prompt_id = id(1);
        let turn = prompt_id.to_string();
        transcript.append([
            entry(
                1,
                EntryData::Prompt {
                    prompt: Prompt::new("table"),
                },
            ),
            entry(
                2,
                EntryData::Transcript(text_in_message(
                    &format!("{turn}:0"),
                    0,
                    &format!("{turn}:0"),
                    "| Col A | Col B |\n| --- | --- |\n| row 1 | b",
                )),
            ),
            entry(
                3,
                EntryData::Transcript(text_in_message(
                    &format!("{turn}:1"),
                    1,
                    &format!("{turn}:0"),
                    "efore |\n| row 2 | after |\n",
                )),
            ),
        ]);
        let rendered = transcript.plain_text(default_options(), None);
        assert!(rendered.contains("before"), "word split healed: {rendered}");
        assert!(
            rendered.contains("row 2"),
            "second row stays inside table: {rendered}"
        );
        assert!(
            !rendered.contains("| row 2 |"),
            "must not fall back to raw pipe prose: {rendered}"
        );
        assert_eq!(
            rendered.matches('└').count(),
            1,
            "table closes once: {rendered}"
        );
    }
}
