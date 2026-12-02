//! The current thread's full transcript, local notes, and live tail.
//!
//! Unlike an append-only scrollback model, the whole transcript stays in
//! memory so display toggles (`ctrl+o`, `ctrl+t`), terminal resizes, late
//! tool updates, and asynchronous hydration can re-render earlier entries in
//! place. Each committed item caches its wrapped, ANSI-encoded rows keyed by
//! render parameters so streaming and spinner ticks avoid re-rendering old
//! entries.

use std::collections::{HashMap, HashSet};

use ratatui::text::Line;
use viz_client::protocol::{
    Body, Entry, EntryData, EntryId, EntryPage, LiveDelta, LiveTurn, TranscriptEntry, UsageCost,
    limits,
};

use super::{
    render,
    terminal::{RenderedRow, encode_rows},
    wrap,
};

/// A trimmed entry whose full payload should be fetched asynchronously.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HydrateRequest {
    pub entry: EntryId,
    /// The stored row holding the latest content (either `entry` or its latest
    /// `ToolUpdate`).
    pub payload: EntryId,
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
struct EntryCache {
    key: EntryCacheKey,
    rows: Vec<RenderedRow>,
}

#[derive(Debug)]
struct NoteCache {
    width: u16,
    rows: Vec<RenderedRow>,
}

#[derive(Debug)]
struct StoredEntry {
    entry: Entry,
    /// The latest stored row holding `entry`'s content.
    payload: EntryId,
    /// The payload already requested for auto-hydration, to avoid duplicate
    /// fetches across reconnect resyncs.
    hydrated_payload: Option<EntryId>,
    cache: Option<EntryCache>,
}

#[derive(Debug)]
struct StoredNote {
    lines: Vec<Line<'static>>,
    cache: Option<NoteCache>,
}

#[derive(Debug)]
enum Item {
    Entry(Box<StoredEntry>),
    Note(StoredNote),
}

/// The full document above the live chrome: committed entries, TUI-local notes,
/// and the running turn's live tail.
#[derive(Debug, Default)]
pub struct Transcript {
    items: Vec<Item>,
    /// Index of each committed entry in [`Self::items`], by [`EntryId`].
    index: HashMap<EntryId, usize>,
    /// Keys of committed transcript entries, to hide their live previews.
    committed: HashSet<String>,
    live: Option<LiveTurn>,
    history: History,
    /// Older pages fetched so far, oldest first. They join [`Self::items`]
    /// together once the oldest arrives, so the terminal redraws its
    /// scrollback once rather than per page.
    older: Vec<Entry>,
}

impl Transcript {
    /// Starts over for another thread.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Appends a TUI-local block (notice, `/diff`, `/session`, banner, etc.).
    pub fn push_note(&mut self, lines: Vec<Line<'static>>) {
        if lines.is_empty() {
            return;
        }
        self.items
            .push(Item::Note(StoredNote { lines, cache: None }));
    }

    /// Accepts a watch baseline (initial snapshot or resync after reconnect),
    /// merging new entries and tool updates without discarding hydrated
    /// payloads or interleaved TUI-local notes. The first baseline, or one
    /// arriving while older history was loading, asks for the page before it.
    pub fn baseline(&mut self, page: EntryPage, live: Option<LiveTurn>) -> Ingested {
        self.live = live;
        let mut ingested = self.append(page.entries);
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
    /// the thread's start, then places all of it before the first entry.
    /// Pages fold tool updates into their entries, so none are skipped.
    pub fn older(&mut self, cursor: EntryId, page: EntryPage) -> Ingested {
        let mut ingested = Ingested::default();
        if self.history != History::Loading(cursor) {
            return ingested;
        }
        let mut entries = page.entries;
        entries.retain(|entry| {
            !matches!(entry.data, EntryData::ToolUpdate { .. })
                && !self.index.contains_key(&entry.id)
        });
        entries.append(&mut self.older);
        self.older = entries;
        if let Some(before) = page.before {
            self.history = History::Loading(before);
            ingested.older = Some(before);
            return ingested;
        }
        self.history = History::Complete;
        let mut admitted = Ingested::default();
        let older: Vec<Item> = std::mem::take(&mut self.older)
            .into_iter()
            .map(|entry| Item::Entry(Box::new(self.admit(entry, &mut admitted))))
            .collect();
        ingested.hydrate = admitted.hydrate;
        let at = self
            .items
            .iter()
            .position(|item| matches!(item, Item::Entry(_)))
            .unwrap_or(self.items.len());
        self.items.splice(at..at, older);
        self.index = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| match item {
                Item::Entry(stored) => Some((stored.entry.id, idx)),
                Item::Note(_) => None,
            })
            .collect();
        ingested
    }

    /// Accepts newly committed entries and applies `ToolUpdate`s in place.
    pub fn append(&mut self, entries: impl IntoIterator<Item = Entry>) -> Ingested {
        let mut ingested = Ingested::default();
        for entry in entries {
            if let EntryData::ToolUpdate {
                entry: target,
                record,
            } = &entry.data
            {
                if let Some(&idx) = self.index.get(target)
                    && let Item::Entry(stored) = &mut self.items[idx]
                {
                    if stored.payload == entry.id {
                        continue;
                    }
                    if let EntryData::Transcript(TranscriptEntry {
                        body: Body::Tool(tool),
                        ..
                    }) = &mut stored.entry.data
                    {
                        (**tool).clone_from(record);
                        stored.entry.full = entry.full;
                        stored.payload = entry.id;
                        stored.cache = None;
                        if needs_auto_hydrate(entry.full)
                            && stored.hydrated_payload != Some(entry.id)
                        {
                            stored.hydrated_payload = Some(entry.id);
                            ingested.hydrate.push(HydrateRequest {
                                entry: *target,
                                payload: entry.id,
                            });
                        }
                    }
                }
                continue;
            }

            if self.index.contains_key(&entry.id) {
                continue;
            }

            let id = entry.id;
            let stored = self.admit(entry, &mut ingested);
            self.index.insert(id, self.items.len());
            self.items.push(Item::Entry(Box::new(stored)));
        }
        ingested
    }

    /// Notes what a new entry means for the app and wraps it for storage.
    fn admit(&mut self, entry: Entry, ingested: &mut Ingested) -> StoredEntry {
        match &entry.data {
            EntryData::Prompt { .. } => ingested.prompt_committed = true,
            EntryData::Run(end) => {
                if let Some(answer) = &end.answer {
                    ingested.last_answer = Some(answer.clone());
                }
                if let Some(cost) = end.usage.as_ref().and_then(|usage| usage.cost.clone()) {
                    ingested.cost = Some(cost);
                }
            }
            EntryData::Transcript(transcript) => {
                self.committed.insert(transcript.key.clone());
                if let Body::Text(segment) = &transcript.body {
                    ingested.last_answer = Some(segment.text.clone());
                }
            }
            _ => {}
        }
        let hydrated_payload = needs_auto_hydrate(entry.full).then(|| {
            ingested.hydrate.push(HydrateRequest {
                entry: entry.id,
                payload: entry.id,
            });
            entry.id
        });
        StoredEntry {
            payload: entry.id,
            entry,
            hydrated_payload,
            cache: None,
        }
    }

    /// Replaces a stored entry with its hydrated full content in place,
    /// returning any newly complete answer text.
    pub fn hydrate(&mut self, entry_id: EntryId, data: EntryData) -> Option<String> {
        let &idx = self.index.get(&entry_id)?;
        let Item::Entry(stored) = &mut self.items[idx] else {
            return None;
        };
        let complete = match (data, &mut stored.entry.data) {
            (
                EntryData::ToolUpdate { record, .. },
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Tool(tool),
                    ..
                }),
            ) => {
                *tool = record;
                true
            }
            (EntryData::ToolUpdate { .. }, _) => false,
            (data, current) => {
                *current = data;
                true
            }
        };
        if complete {
            stored.entry.full = None;
            stored.cache = None;
        }
        match &stored.entry.data {
            EntryData::Transcript(TranscriptEntry {
                body: Body::Text(segment),
                ..
            }) => Some(segment.text.clone()),
            EntryData::Run(end) => end.answer.clone(),
            _ => None,
        }
    }

    /// Accepts a change to the live tail.
    pub fn live(&mut self, delta: LiveDelta) {
        delta.apply(&mut self.live);
    }

    /// The newest unsettled tool call in the current turn, for status text.
    pub fn running_tool(&self) -> Option<&str> {
        let mut live: Vec<&TranscriptEntry> = self
            .live
            .iter()
            .flat_map(|live| &live.entries)
            .filter(|entry| !self.committed.contains(&entry.key))
            .collect();
        live.sort_by_key(|entry| entry.order);
        if let Some(title) = live.into_iter().rev().find_map(unsettled_tool_title) {
            return Some(title);
        }
        for item in self.items.iter().rev() {
            let Item::Entry(stored) = item else {
                continue;
            };
            match &stored.entry.data {
                EntryData::Run(_) => break,
                EntryData::Transcript(entry) => {
                    if let Some(title) = unsettled_tool_title(entry) {
                        return Some(title);
                    }
                }
                _ => {}
            }
        }
        None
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
        let key = EntryCacheKey {
            width,
            options,
            cwd_generation,
        };
        for item in &mut self.items {
            match item {
                Item::Note(note) => {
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
                        push_block(&mut out, &cache.rows);
                    }
                }
                Item::Entry(stored) => {
                    let cached = stored.cache.as_ref().is_some_and(|cache| cache.key == key);
                    if !cached {
                        let lines = render::entry(&stored.entry, options, cwd);
                        let wrapped = wrap::lines(&lines, width);
                        let mut rows = encode_rows(&wrapped, width);
                        match &stored.entry.data {
                            EntryData::Prompt { .. } => {
                                if let Some(first) = rows.first_mut() {
                                    first.marks.prompt_start = true;
                                }
                                if let Some(last) = rows.last_mut() {
                                    last.marks.output_start = true;
                                }
                            }
                            EntryData::Run(_) => {
                                if let Some(last) = rows.last_mut() {
                                    last.marks.turn_end = true;
                                }
                            }
                            _ => {}
                        }
                        stored.cache = Some(EntryCache { key, rows });
                    }
                    if let Some(cache) = &stored.cache {
                        if cache.rows.is_empty() && matches!(stored.entry.data, EntryData::Run(_)) {
                            if let Some(last) = out.last_mut() {
                                last.marks.turn_end = true;
                            }
                        } else {
                            push_block(&mut out, &cache.rows);
                        }
                    }
                }
            }
        }
        if include_live {
            if let Some(prompt) = pending_prompt {
                let wrapped = wrap::lines(&render::prompt_lines(prompt), width);
                let rows = encode_rows(&wrapped, width);
                push_block(&mut out, &rows);
            }
            let mut live: Vec<&TranscriptEntry> = self
                .live
                .iter()
                .flat_map(|live| &live.entries)
                .filter(|entry| !self.committed.contains(&entry.key))
                .collect();
            live.sort_by_key(|entry| entry.order);
            for entry in live {
                let rendered = render::transcript(entry, options, cwd);
                let wrapped = wrap::lines(&rendered, width);
                let rows = encode_rows(&wrapped, width);
                push_block(&mut out, &rows);
            }
        }
        out
    }

    /// Plain-text rendering of stored entries and notes, for unit tests.
    #[cfg(test)]
    pub fn plain_text(&self, options: render::Options, cwd: Option<&str>) -> String {
        let mut lines: Vec<String> = Vec::new();
        for item in &self.items {
            match item {
                Item::Note(note) => {
                    lines.extend(note.lines.iter().map(ToString::to_string));
                }
                Item::Entry(stored) => {
                    lines.extend(
                        render::entry(&stored.entry, options, cwd)
                            .iter()
                            .map(ToString::to_string),
                    );
                }
            }
        }
        lines.join("\n")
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

fn unsettled_tool_title(entry: &TranscriptEntry) -> Option<&str> {
    match &entry.body {
        Body::Tool(tool) if !tool.status.is_settled() => Some(tool.title.as_str()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{
        Prompt, RunEnd, Segment, ToolCall, ToolCallStatus, ToolPayload, TranscriptEntry,
    };

    use super::*;

    fn id(n: u128) -> EntryId {
        EntryId::from_u128(n)
    }

    fn entry(n: u128, data: EntryData) -> Entry {
        Entry {
            id: id(n),
            full: None,
            data,
        }
    }

    fn text(key: &str, order: u64, text: &str) -> TranscriptEntry {
        TranscriptEntry {
            key: key.into(),
            order,
            body: Body::Text(Segment {
                text: text.into(),
                message: key.into(),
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
                task_id: None,
                raw_input: None,
                raw_output: None,
                content: Vec::new(),
                terminals: Vec::new(),
                parent: None,
                started_at: None,
                ended_at: None,
                exit: None,
                viz: None,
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
        assert_eq!(
            ingested.hydrate,
            [HydrateRequest {
                entry: id(2),
                payload: id(4),
            }]
        );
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

        let resync = transcript.baseline(page(Vec::new(), Some(id(5))), None);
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
        let ingested = transcript.baseline(page(vec![trimmed.clone()], None), None);
        assert_eq!(ingested.hydrate.len(), 1);
        transcript.push_note(vec![Line::from("local note")]);
        transcript.hydrate(
            id(1),
            EntryData::Transcript(tool("t:0", 0, ToolCallStatus::Completed, Some("full body"))),
        );

        let second = entry(2, EntryData::Transcript(text("t:1", 1, "second")));
        let resync = transcript.baseline(page(vec![trimmed, second], None), None);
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
}
