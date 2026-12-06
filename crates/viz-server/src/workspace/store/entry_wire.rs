//! Per-kind wire projection for transcript entries (never omitting entire
//! cards) and range reads for entries kept in the blob store.

use std::io;

use serde::Serialize;
use serde_json::Value;
use viz_protocol::{
    Body, Compaction, ContentBlock, ContentKind, Entry, EntryData, EntryId, LiveTurn, Media, Plan,
    PlanContent, Segment, ThreadId, ToolCall, ToolContent, ToolDiff, TranscriptEntry, limits,
};

use super::{super::Workspace, transcript::entry_payload};
use crate::error::Error;

const ENTRY_BUDGET: usize = limits::ENTRY_WIRE_BUDGET;
const TEXT_CAP: usize = limits::TOOL_TEXT_WIRE_BYTES;
const DIFF_CONTEXT_LINES: usize = 3;
const DIFF_TEXT_CAP: usize = TEXT_CAP * 2;

/// Zero-allocation writer counting exact JSON byte length.
struct CountingWriter(usize);

impl io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Computes the exact serialized JSON byte length of `value` without
/// allocating an intermediate `String` or `Vec<u8>`.
pub(in crate::workspace) fn serialized_len(value: &impl Serialize) -> usize {
    let mut counter = CountingWriter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

fn fits(value: &impl Serialize, budget: usize) -> bool {
    serialized_len(value) <= budget
}

/// Projects `entry` for control-plane wire delivery without ever emitting an
/// omitted placeholder, setting `entry.full = Some(stored_bytes)` whenever
/// user-visible content was shortened. Returns the projected JSON byte length,
/// which never exceeds [`limits::ENTRY_WIRE_BUDGET`].
///
/// An entry read back from the database may already carry `full` and a
/// projection written by an older build. The projection is still re-applied,
/// so a stale stored preview cannot bypass the wire budget.
pub(in crate::workspace) fn preview(entry: &mut Entry, stored_bytes: u64) -> usize {
    let previous_full = entry.full;
    // Reserve the wrapper and the `full` marker before shrinking the body, so
    // the serialized entry, not just its data, respects the budget.
    if entry.full.is_none() {
        entry.full = Some(stored_bytes);
    }
    let wrapper = serialized_len(entry).saturating_sub(serialized_len(&entry.data));
    let budget = ENTRY_BUDGET.saturating_sub(wrapper);
    let changed = project_data(&mut entry.data, budget);
    entry.full = if changed {
        previous_full.or(Some(stored_bytes))
    } else {
        previous_full
    };
    debug_assert!(
        fits(entry, ENTRY_BUDGET),
        "entry projection exceeded {ENTRY_BUDGET} bytes"
    );
    serialized_len(entry)
}

/// Applies the typed projection to an entry body. Kind-specific trimming
/// keeps the useful shape; an entry that still does not fit falls back to the
/// smallest shape that preserves its identity and hydration path.
pub(super) fn project_data(data: &mut EntryData, budget: usize) -> bool {
    let changed = typed_preview(data, budget);
    if fits(data, budget) {
        return changed;
    }
    let minimal = minimal_data(data);
    if fits(&minimal, budget) {
        *data = minimal;
        return true;
    }
    changed
}

fn typed_preview(data: &mut EntryData, budget: usize) -> bool {
    let over = !fits(data, budget);
    match data {
        EntryData::Transcript(segment) => project_transcript(segment, budget),
        EntryData::ToolUpdate { record, .. } => tool_preview(record, budget),
        EntryData::Prompt { prompt } => {
            if !over {
                return false;
            }
            let mut text = prompt.display_text();
            truncate_head(&mut text, TEXT_CAP);
            *prompt = viz_protocol::Prompt::new(text);
            true
        }
        EntryData::TaskResult { text, outcome, .. } => {
            if !over {
                return false;
            }
            truncate_head(text, TEXT_CAP);
            if let Some(outcome) = outcome {
                truncate_head(&mut outcome.title, TEXT_CAP);
                truncate_head(&mut outcome.environment, TEXT_CAP);
            }
            true
        }
        EntryData::Run(end) => {
            if !over {
                return false;
            }
            if let Some(error) = &mut end.error {
                truncate_head(error, TEXT_CAP);
            }
            if let Some(answer) = &mut end.answer {
                truncate_head(answer, TEXT_CAP);
            }
            true
        }
        EntryData::Continued | EntryData::Resumed => false,
    }
}

fn minimal_data(data: &EntryData) -> EntryData {
    match data {
        EntryData::Prompt { .. } => EntryData::Prompt {
            prompt: viz_protocol::Prompt::new(String::new()),
        },
        EntryData::Transcript(segment) => EntryData::Transcript(minimal_segment(segment)),
        EntryData::ToolUpdate { entry, record } => EntryData::ToolUpdate {
            entry: *entry,
            record: Box::new(minimal_tool(record)),
        },
        EntryData::Run(end) => EntryData::Run(viz_protocol::RunEnd {
            stop_reason: end.stop_reason.clone(),
            error: None,
            failure: end.failure.clone(),
            answer: None,
            usage: None,
        }),
        EntryData::Continued => EntryData::Continued,
        EntryData::Resumed => EntryData::Resumed,
        EntryData::TaskResult { task, .. } => EntryData::TaskResult {
            task: *task,
            text: String::new(),
            outcome: None,
        },
    }
}

fn minimal_segment(segment: &TranscriptEntry) -> TranscriptEntry {
    TranscriptEntry {
        key: truncate_owned(&segment.key, 256),
        order: segment.order,
        body: minimal_body(&segment.body),
    }
}

fn minimal_body(body: &Body) -> Body {
    match body {
        Body::Text(segment) | Body::Thought(segment) => {
            let segment = Segment {
                text: String::new(),
                message: truncate_owned(&segment.message, 256),
                started_at: segment.started_at,
                ended_at: segment.ended_at,
            };
            if matches!(body, Body::Text(_)) {
                Body::Text(segment)
            } else {
                Body::Thought(segment)
            }
        }
        Body::Media(media) => Body::Media(Box::new(Media {
            block: ContentBlock {
                kind: media.block.kind,
                payload: Value::Object(serde_json::Map::new()),
            },
            blob: media.blob.as_ref().map(|blob| viz_protocol::MediaBlob {
                id: truncate_owned(&blob.id, 256),
                mime: truncate_owned(&blob.mime, 256),
                size: blob.size,
            }),
            source: media.source,
            at: media.at,
        })),
        Body::Tool(tool) => Body::Tool(Box::new(minimal_tool(tool))),
        Body::Plan(plan) => Body::Plan(Plan {
            id: plan.id.as_deref().map(|id| truncate_owned(id, 256)),
            at: plan.at,
            content: match &plan.content {
                PlanContent::Items { .. } => PlanContent::Items {
                    entries: Vec::new(),
                },
                PlanContent::Markdown { path, .. } => PlanContent::Markdown {
                    text: String::new(),
                    path: path.as_deref().map(|path| truncate_owned(path, 256)),
                },
            },
        }),
        Body::Compaction(compaction) => Body::Compaction(Compaction {
            id: truncate_owned(&compaction.id, 256),
            status: compaction.status,
            summary: String::new(),
            error: None,
            tokens_before: compaction.tokens_before,
            tokens_after: compaction.tokens_after,
            started_at: compaction.started_at,
            ended_at: compaction.ended_at,
        }),
    }
}

fn minimal_tool(record: &ToolCall) -> ToolCall {
    let mut minimal = ToolCall::new(truncate_owned(&record.id, 256));
    minimal.title = truncate_owned(&record.title, 256);
    minimal.name = record.name.as_deref().map(|name| truncate_owned(name, 256));
    minimal.kind = record.kind.as_deref().map(|kind| truncate_owned(kind, 256));
    minimal.status = record.status;
    minimal.started_at = record.started_at;
    minimal.ended_at = record.ended_at;
    minimal.exit = record.exit.as_ref().map(|exit| viz_protocol::Exit {
        code: exit.code,
        signal: exit
            .signal
            .as_deref()
            .map(|signal| truncate_owned(signal, 256)),
    });
    minimal
}

pub(in crate::workspace) fn truncate_owned(text: &str, cap: usize) -> String {
    let mut text = text.to_owned();
    truncate_head(&mut text, cap);
    text
}

/// Projects an in-progress live turn for streaming watchers in place.
pub(in crate::workspace) fn live_preview(mut live: LiveTurn) -> LiveTurn {
    for entry in &mut live.entries {
        let _ = project_transcript(entry, ENTRY_BUDGET);
    }
    // Entries are in start order, and the newest ones are what a live watcher
    // is waiting for, so keep the longest suffix that fits. A dropped prefix
    // reaches clients as `LiveDelta::remove`.
    let mut budget = limits::FIRST_PAGE_WIRE_BYTES;
    let mut kept = 0;
    for entry in live.entries.iter().rev() {
        let bytes = serialized_len(entry) + 1;
        if bytes > budget {
            break;
        }
        budget -= bytes;
        kept += 1;
    }
    live.entries.drain(..live.entries.len() - kept);
    live
}

fn project_transcript(entry: &mut TranscriptEntry, budget: usize) -> bool {
    let mut changed = truncate_head(&mut entry.key, 256);
    if let Body::Text(segment) | Body::Thought(segment) = &mut entry.body {
        changed |= truncate_head(&mut segment.message, 256);
    }
    let wrapper = serialized_len(&*entry).saturating_sub(serialized_len(&entry.body));
    let body_budget = budget.saturating_sub(wrapper);
    let over = !fits(entry, budget);
    let changed = changed
        | match &mut entry.body {
            Body::Text(segment) | Body::Thought(segment) => {
                if over {
                    truncate_head(&mut segment.text, TEXT_CAP)
                } else {
                    false
                }
            }
            Body::Tool(tool) => tool_preview(tool, body_budget),
            Body::Plan(plan) => plan_preview(plan, body_budget),
            Body::Compaction(compaction) => compaction_preview(compaction, body_budget),
            Body::Media(media) => media_preview(media, body_budget),
        };
    if fits(entry, budget) {
        return changed;
    }
    let minimal = minimal_segment(entry);
    if fits(&minimal, budget) {
        *entry = minimal;
        return true;
    }
    changed
}

fn plan_preview(plan: &mut Plan, budget: usize) -> bool {
    if fits(plan, budget) {
        return false;
    }
    let mut changed = plan.id.as_mut().is_some_and(|id| truncate_head(id, 256));
    let content_wrapper = match &plan.content {
        PlanContent::Items { entries } => {
            serialized_len(&*plan).saturating_sub(serialized_len(entries))
        }
        PlanContent::Markdown { .. } => 0,
    };
    match &mut plan.content {
        PlanContent::Markdown { text, path } => {
            changed |= truncate_head(text, TEXT_CAP);
            changed |= path.as_mut().is_some_and(|path| truncate_head(path, 256));
        }
        PlanContent::Items { entries } => {
            for entry in &mut *entries {
                changed |= truncate_head(&mut entry.content, TEXT_CAP);
            }
            let original = entries.len();
            let content_budget = budget.saturating_sub(content_wrapper);
            while entries.len() > 1 && serialized_len(&*entries) > content_budget {
                entries.pop();
            }
            changed |= entries.len() != original;
        }
    }
    changed
}

fn compaction_preview(compaction: &mut Compaction, budget: usize) -> bool {
    if fits(compaction, budget) {
        return false;
    }
    truncate_head(&mut compaction.id, 256)
        | truncate_head(&mut compaction.summary, TEXT_CAP)
        | compaction
            .error
            .as_mut()
            .is_some_and(|error| truncate_head(error, TEXT_CAP))
}

fn media_preview(media: &mut Media, budget: usize) -> bool {
    if fits(media, budget) {
        return false;
    }
    let mut changed = cap_json_strings(&mut media.block.payload, TEXT_CAP);
    if let Some(blob) = &mut media.blob {
        changed |= truncate_head(&mut blob.id, 256);
        changed |= truncate_head(&mut blob.mime, 256);
    }
    changed
}

fn tool_preview(tool: &mut ToolCall, budget: usize) -> bool {
    let mut changed = false;
    changed |= truncate_head(&mut tool.id, 256);
    changed |= truncate_head(&mut tool.title, 256);
    changed |= tool
        .name
        .as_mut()
        .is_some_and(|name| truncate_head(name, 256));
    changed |= tool
        .kind
        .as_mut()
        .is_some_and(|kind| truncate_head(kind, 256));
    if tool.meta.take().is_some() {
        changed = true;
    }
    changed |= tool
        .arguments
        .as_mut()
        .is_some_and(|arguments| truncate_head(arguments, TEXT_CAP));

    let settled = tool.status.is_settled();
    changed |= tool
        .display_output
        .as_mut()
        .is_some_and(|text| trim_for_status(text, TEXT_CAP, settled));
    if tool.raw_output.take().is_some() {
        changed = true;
    }
    if tool
        .raw_input
        .as_ref()
        .is_some_and(|raw| !fits(raw, TEXT_CAP))
    {
        let mut preview = tool.input_text().unwrap_or_default();
        truncate_head(&mut preview, TEXT_CAP);
        tool.raw_input = Some(Value::String(preview));
        changed = true;
    }

    changed |= targets_preview(&mut tool.locations);
    changed |= payload_preview(&mut tool.payload);
    if let Some(review) = &mut tool.review {
        for text in [
            &mut review.target,
            &mut review.action,
            &mut review.verdict,
            &mut review.risk,
            &mut review.authorization,
            &mut review.rationale,
        ] {
            changed |= text.as_mut().is_some_and(|text| truncate_head(text, 1024));
        }
    }
    if let Some(exit) = &mut tool.exit {
        changed |= exit
            .signal
            .as_mut()
            .is_some_and(|signal| truncate_head(signal, 256));
    }

    for content in &mut tool.content {
        changed |= match content {
            ToolContent::Diff(diff) => trim_diff(diff),
            ToolContent::Block(block) => {
                if block.kind == ContentKind::Text
                    && let Some(Value::String(text)) = block.payload.get_mut("text")
                {
                    trim_for_status(text, TEXT_CAP, settled)
                } else {
                    cap_json_strings(&mut block.payload, TEXT_CAP)
                }
            }
            ToolContent::Terminal(id) => truncate_head(id, 256),
        };
    }
    for terminal in &mut tool.terminals {
        changed |= truncate_head(&mut terminal.id, 256);
        changed |= trim_for_status(&mut terminal.output, TEXT_CAP, settled);
    }

    let original = tool.content.len();
    while !fits(tool, budget) && !tool.content.is_empty() {
        tool.content.pop();
    }
    changed |= tool.content.len() != original;
    let original = tool.terminals.len();
    while !fits(tool, budget) && !tool.terminals.is_empty() {
        tool.terminals.pop();
    }
    changed | (tool.terminals.len() != original)
}

fn payload_preview(payload: &mut viz_protocol::ToolPayload) -> bool {
    use viz_protocol::ToolPayload;
    match payload {
        ToolPayload::Execute { command, .. } => command
            .as_mut()
            .is_some_and(|command| truncate_head(command, TEXT_CAP)),
        ToolPayload::Read { targets } | ToolPayload::Edit { targets, .. } => {
            targets_preview(targets)
        }
        ToolPayload::Search { query, matches } => {
            query
                .as_mut()
                .is_some_and(|query| truncate_head(query, TEXT_CAP))
                | matches_preview(matches)
        }
        ToolPayload::Fetch { url, matches } => {
            url.as_mut().is_some_and(|url| truncate_head(url, 1024)) | matches_preview(matches)
        }
        ToolPayload::Mcp { summary } | ToolPayload::Other { summary } => summary
            .as_mut()
            .is_some_and(|summary| truncate_head(summary, TEXT_CAP)),
    }
}

fn targets_preview(targets: &mut Vec<viz_protocol::FileTarget>) -> bool {
    let mut changed = false;
    for target in &mut *targets {
        changed |= truncate_head(&mut target.path, 1024);
    }
    let original = targets.len();
    targets.truncate(64);
    changed | (targets.len() != original)
}

fn matches_preview(matches: &mut Vec<viz_protocol::SearchMatch>) -> bool {
    use viz_protocol::SearchMatch;
    let mut changed = false;
    for matched in &mut *matches {
        changed |= match matched {
            SearchMatch::File { target, snippet } => {
                truncate_head(&mut target.path, 1024) | truncate_head(snippet, TEXT_CAP)
            }
            SearchMatch::Web { url, snippet } => {
                truncate_head(url, 1024) | truncate_head(snippet, TEXT_CAP)
            }
        };
    }
    let original = matches.len();
    matches.truncate(64);
    changed | (matches.len() != original)
}

/// Caps strings inside an ACP block payload, whose extension fields are not
/// typed by viz. Structural shape is preserved so clients can still render it.
fn cap_json_strings(value: &mut Value, limit: usize) -> bool {
    match value {
        Value::String(text) => truncate_head(text, limit),
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= cap_json_strings(item, limit);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for item in map.values_mut() {
                changed |= cap_json_strings(item, limit);
            }
            changed
        }
        _ => false,
    }
}

/// Trims a [`ToolDiff`] to its changed line span plus [`DIFF_CONTEXT_LINES`]
/// of surrounding context, setting [`ToolDiff::skip`] to the number of leading
/// unchanged lines removed so line numbers and diff stats stay exact.
///
/// Returns `true` only when the changed region itself still had to be
/// truncated past [`DIFF_TEXT_CAP`].
fn trim_diff(diff: &mut ToolDiff) -> bool {
    if let Some(old) = diff.old_text.as_deref() {
        let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
        let new_lines: Vec<&str> = diff.new_text.split_inclusive('\n').collect();
        let mut prefix = 0usize;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < old_lines.len().saturating_sub(prefix)
            && suffix < new_lines.len().saturating_sub(prefix)
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let start = prefix.saturating_sub(DIFF_CONTEXT_LINES);
        let old_end = (old_lines.len() - suffix + DIFF_CONTEXT_LINES).min(old_lines.len());
        let new_end = (new_lines.len() - suffix + DIFF_CONTEXT_LINES).min(new_lines.len());
        if start > 0 || old_end < old_lines.len() || new_end < new_lines.len() {
            let trimmed_old = old_lines[start..old_end].concat();
            let trimmed_new = new_lines[start..new_end].concat();
            diff.old_text = Some(trimmed_old);
            diff.new_text = trimmed_new;
            diff.skip = diff
                .skip
                .saturating_add(u32::try_from(start).unwrap_or(u32::MAX));
        }
    }
    let old_clipped = diff
        .old_text
        .as_mut()
        .is_some_and(|old| truncate_head(old, DIFF_TEXT_CAP));
    let new_clipped = truncate_head(&mut diff.new_text, DIFF_TEXT_CAP);
    old_clipped || new_clipped
}

fn trim_for_status(text: &mut String, limit: usize, settled: bool) -> bool {
    if settled {
        truncate_head(text, limit)
    } else {
        truncate_tail(text, limit)
    }
}

fn truncate_head(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    text.truncate(text.floor_char_boundary(limit));
    true
}

fn truncate_tail(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let cut = text.ceil_char_boundary(text.len().saturating_sub(limit));
    text.drain(..cut);
    true
}

/// Reads a byte range from one immutable payload at the requested revision.
/// Inline entries are bounded, and oversized entries are read directly from
/// disk.
pub(in crate::workspace) async fn read_entry_chunk(
    workspace: &Workspace,
    thread: ThreadId,
    entry: EntryId,
    expected_rev: Option<u64>,
    offset: u64,
    len: usize,
) -> Result<(Vec<u8>, u64, u64), Error> {
    let blobs = workspace.blobs.clone();
    let (stored, file) = workspace
        .db
        .read(move |db| {
            let stored = entry_payload(db, thread, entry)?;
            if expected_rev.is_some_and(|wanted| wanted != stored.rev) {
                return Err(Error::unavailable(
                    "entry changed between reads; restart at offset zero",
                ));
            }
            let file = stored.open(&blobs)?;
            Ok((stored, file))
        })
        .await?;
    let rev = stored.rev;
    let (chunk, total_size) = if let Some(file) = file {
        file.range(offset, len)
            .await
            .map_err(|error| Error::EntryPayload(Box::new(error)))?
    } else {
        let bytes = stored.data.into_bytes();
        let total = bytes.len() as u64;
        let from = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let through = from.saturating_add(len).min(bytes.len());
        (bytes[from..through].to_vec(), total)
    };
    if offset > total_size {
        return Err(Error::invalid("entry offset is past end of row"));
    }
    Ok((chunk, total_size, rev))
}

#[cfg(test)]
mod tests {
    use viz_protocol::{
        ContentBlock, ContentKind, EntryData, EntryId, FileTarget, LiveTurn, Location, SearchMatch,
        ToolPayload, TranscriptEntry,
    };

    use super::*;

    fn oversized_tool_entry() -> Entry {
        let mut tool = ToolCall::new("tool-1".to_owned());
        tool.title = "T".repeat(2 * 1024 * 1024);
        tool.locations = vec![FileTarget {
            path: "L".repeat(1024 * 1024),
            location: Location {
                line: None,
                end_line: None,
            },
        }];
        tool.payload = ToolPayload::Search {
            query: Some("query".to_owned()),
            matches: vec![SearchMatch::Web {
                url: "https://example.com".to_owned(),
                snippet: "S".repeat(1024 * 1024),
            }],
        };
        tool.content = vec![ToolContent::Block(Box::new(ContentBlock {
            kind: ContentKind::Text,
            payload: serde_json::json!({"type": "text", "text": "C".repeat(1024 * 1024)}),
        }))];
        Entry {
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "tool-key".to_owned(),
                order: 0,
                body: Body::Tool(Box::new(tool)),
            }),
        }
    }

    #[test]
    fn oversized_tool_projection_never_exceeds_the_wire_budget() {
        let mut entry = oversized_tool_entry();
        let size = preview(&mut entry, 4 * 1024 * 1024);
        assert_eq!(size, serialized_len(&entry));
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(4 * 1024 * 1024));
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Tool(tool),
            ..
        }) = &entry.data
        else {
            panic!("expected a tool entry");
        };
        assert_eq!(tool.id, "tool-1");
        assert!(tool.title.len() < 2 * 1024 * 1024);
        assert!(
            tool.locations
                .iter()
                .all(|location| location.path.len() < 1024 * 1024),
            "an oversized location was not bounded"
        );
    }

    #[test]
    fn oversized_tool_content_is_trimmed_with_its_tool() {
        let mut tool = ToolCall::new("tool-1".to_owned());
        tool.title = "Read file".to_owned();
        tool.content = vec![ToolContent::Block(Box::new(ContentBlock {
            kind: ContentKind::Text,
            payload: serde_json::json!({"type": "text", "text": "C".repeat(1024 * 1024)}),
        }))];
        let mut entry = Entry {
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "tool-key".to_owned(),
                order: 0,
                body: Body::Tool(Box::new(tool)),
            }),
        };
        let stored = 2 * 1024 * 1024;
        let size = preview(&mut entry, stored);
        assert_eq!(size, serialized_len(&entry));
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(stored));
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Tool(tool),
            ..
        }) = &entry.data
        else {
            panic!("the projection replaced a tool with another body variant");
        };
        assert_eq!(tool.title, "Read file");
        assert_eq!(tool.content.len(), 1);
        let ToolContent::Block(block) = &tool.content[0] else {
            panic!("the projection replaced the tool content block");
        };
        let text = block
            .payload
            .get("text")
            .and_then(Value::as_str)
            .expect("text content");
        assert_eq!(text.len(), TEXT_CAP);
    }

    #[test]
    fn the_entry_wrapper_counts_against_the_wire_budget() {
        let mut entry = Entry {
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "text-key".to_owned(),
                order: 0,
                body: Body::Text(Segment {
                    text: "x".repeat(ENTRY_BUDGET - 20),
                    message: String::new(),
                    started_at: None,
                    ended_at: None,
                }),
            }),
        };
        assert!(
            serialized_len(&entry) > ENTRY_BUDGET,
            "the fixture did not cross the wrapper boundary"
        );
        let stored = 4 * 1024 * 1024;
        let size = preview(&mut entry, stored);
        assert_eq!(size, serialized_len(&entry));
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(stored));
    }

    #[test]
    fn an_unshrinkable_tool_falls_back_to_a_tool_not_blank_text() {
        let mut tool = ToolCall::new("tool-1".to_owned());
        tool.title = "Read file".to_owned();
        tool.status = viz_protocol::ToolCallStatus::Completed;
        tool.content = vec![ToolContent::Block(Box::new(ContentBlock {
            kind: ContentKind::Other,
            payload: Value::Object(
                (0..20_000)
                    .map(|index| (format!("k{index}"), Value::from(0)))
                    .collect(),
            ),
        }))];
        let mut entry = Entry {
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "tool-key".to_owned(),
                order: 0,
                body: Body::Tool(Box::new(tool)),
            }),
        };
        let stored = 4 * 1024 * 1024;
        let size = preview(&mut entry, stored);
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(stored));
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Tool(tool),
            ..
        }) = &entry.data
        else {
            panic!("the fallback replaced a tool with another body variant");
        };
        assert_eq!(tool.id, "tool-1");
        assert_eq!(tool.title, "Read file");
        assert_eq!(tool.status, viz_protocol::ToolCallStatus::Completed);
        assert_eq!(tool.content.len(), 0);
    }

    #[test]
    fn live_preview_keeps_the_newest_entries_that_fit() {
        let entries = (0..16)
            .map(|index| TranscriptEntry {
                key: format!("entry-{index}"),
                order: index,
                body: Body::Text(Segment {
                    text: "x".repeat(120 * 1024),
                    message: format!("message-{index}"),
                    started_at: None,
                    ended_at: None,
                }),
            })
            .collect::<Vec<_>>();
        let newest = entries.last().unwrap().key.clone();
        let live = live_preview(LiveTurn {
            turn: "turn".to_owned(),
            entries,
        });
        assert_eq!(
            live.entries.last().map(|entry| entry.key.as_str()),
            Some(newest.as_str()),
            "the newest entry was dropped from the live preview"
        );
        assert!(
            live.entries.len() < 16,
            "the fixture did not exceed one live page"
        );
        let bytes = live
            .entries
            .iter()
            .map(|entry| serialized_len(entry) + 1)
            .sum::<usize>();
        assert!(
            bytes <= limits::FIRST_PAGE_WIRE_BYTES,
            "the live preview kept {bytes} bytes"
        );
    }

    #[test]
    fn stale_stored_projection_is_still_bounded() {
        let mut entry = oversized_tool_entry();
        entry.full = Some(123);
        entry.data = match entry.data {
            EntryData::Transcript(mut segment) => {
                let Body::Tool(mut tool) = segment.body else {
                    unreachable!();
                };
                tool.title = "T".repeat(2 * 1024 * 1024);
                segment.body = Body::Tool(tool);
                EntryData::Transcript(segment)
            }
            _ => unreachable!(),
        };
        let size = preview(&mut entry, 4 * 1024 * 1024);
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(123));
    }
}
