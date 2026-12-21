//! Shared transcript presentation helpers: turn outcomes, bounded tool-output
//! previews, structured line/word diff previews, and borrowed views used by
//! frontends.

use std::ops::Range;

use similar::{ChangeTag, TextDiff};
use viz_client::{ThreadView, short_thread_id};
use viz_protocol::{
    DeltaKind, EntryId, ThreadRef, ToolCall, ToolDiff, ToolKind, ToolStatus, TurnOutcome,
};

/// Maximum lines of tool output shown in a transcript preview.
pub const TOOL_OUTPUT_PREVIEW_LINES: usize = 16;
/// Default maximum diff lines included in a timeline tool preview.
pub const DIFF_PREVIEW_LINES: usize = 60;

/// Kind of one line (or inline diff segment) in a [`DiffPreview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    /// Added content.
    Insert,
    /// Removed content.
    Delete,
    /// Unchanged context.
    Equal,
}

/// One line of a [`ToolDiff`] with its change kind and word-level segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    /// Whether the line was added, removed, or unchanged.
    pub kind: DiffKind,
    /// Line text without its trailing newline.
    pub text: String,
    /// Word-level segments partitioning `0..text.len()`.
    pub segments: Vec<DiffSegment>,
}

/// One word-level segment within a [`DiffLine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSegment {
    /// Byte range within the line's text.
    pub range: Range<usize>,
    /// Whether this word was added, removed, or unchanged.
    pub kind: DiffKind,
}

/// One bounded unified-diff hunk with line and word-level changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// Zero-based line index in the old text.
    pub old_start: usize,
    /// Number of old lines represented by the hunk.
    pub old_len: usize,
    /// Zero-based line index in the new text.
    pub new_start: usize,
    /// Number of new lines represented by the hunk.
    pub new_len: usize,
    /// Lines in this hunk.
    pub lines: Vec<DiffLine>,
}

/// Bounded structured diff preview for a tool call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffPreview {
    /// Display path when it adds information beyond the tool call's path.
    pub path: Option<String>,
    /// Structured hunks with old/new line spans.
    pub hunks: Vec<DiffHunk>,
    /// Flattened included lines, in original order.
    pub lines: Vec<DiffLine>,
    /// Number of lines omitted after [`Self::lines`].
    pub omitted: usize,
}

/// Bounded tool-output preview, including streamed output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutputPreview {
    /// First lines of output.
    pub lines: Vec<String>,
    /// Number of output lines omitted after [`Self::lines`].
    pub omitted: usize,
    /// Whether the harness truncated output when ingest stored it.
    pub truncated: bool,
}

impl ToolOutputPreview {
    /// Whether there is no output to display.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// Short human-readable label for a terminal turn outcome.
#[must_use]
pub const fn outcome_label(outcome: TurnOutcome) -> &'static str {
    match outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Failed => "failed",
        TurnOutcome::Cancelled => "cancelled",
        TurnOutcome::Interrupted => "interrupted",
    }
}

/// Shared presentation view over a subagent task result.
#[derive(Debug, Clone, Copy)]
pub struct SubagentView<'a> {
    child: &'a ThreadRef,
    title: &'a str,
    outcome: TurnOutcome,
    summary: &'a str,
}

impl<'a> SubagentView<'a> {
    /// Wraps a child task result for display.
    #[must_use]
    pub const fn new(
        child: &'a ThreadRef,
        title: &'a str,
        outcome: TurnOutcome,
        summary: &'a str,
    ) -> Self {
        Self {
            child,
            title,
            outcome,
            summary,
        }
    }

    /// Actor label for the row.
    #[must_use]
    pub const fn actor(&self) -> &'static str {
        "subagent"
    }

    /// Trimmed child title, falling back to the short thread identifier.
    #[must_use]
    pub fn title(&self) -> String {
        let title = self.title.trim();
        if title.is_empty() {
            short_thread_id(&self.child.thread_id)
        } else {
            title.to_owned()
        }
    }

    /// Terminal outcome label.
    #[must_use]
    pub const fn outcome_label(&self) -> &'static str {
        outcome_label(self.outcome)
    }

    /// Terminal outcome value.
    #[must_use]
    pub const fn outcome(&self) -> TurnOutcome {
        self.outcome
    }

    /// Short identity label for the child thread.
    #[must_use]
    pub fn identity(&self) -> String {
        format!("@{}", short_thread_id(&self.child.thread_id))
    }

    /// Result summary, when present.
    #[must_use]
    pub fn summary(&self) -> Option<&'a str> {
        let summary = self.summary.trim();
        (!summary.is_empty()).then_some(summary)
    }
}

/// Borrowed presentation view over a [`ToolCall`].
#[derive(Debug, Clone, Copy)]
pub struct ToolView<'a> {
    call: &'a ToolCall,
}

impl<'a> ToolView<'a> {
    /// Wraps `call` for display.
    #[must_use]
    pub const fn new(call: &'a ToolCall) -> Self {
        Self { call }
    }

    /// Short human-readable kind label.
    #[must_use]
    pub const fn kind_label(&self) -> &'static str {
        match self.call.kind {
            ToolKind::Read => "read",
            ToolKind::Edit => "edit",
            ToolKind::Write => "write",
            ToolKind::Bash => "bash",
            ToolKind::Search => "search",
            ToolKind::Fetch => "fetch",
            ToolKind::Plan => "plan",
            ToolKind::Other => "tool",
        }
    }

    /// Short human-readable status label.
    #[must_use]
    pub const fn status_label(&self) -> &'static str {
        match self.call.status {
            ToolStatus::Running => "running",
            ToolStatus::Completed => "done",
            ToolStatus::Failed => "failed",
        }
    }

    /// Trimmed title, when the call has one.
    #[must_use]
    pub fn title(&self) -> Option<&'a str> {
        let title = self.call.title.trim();
        (!title.is_empty()).then_some(title)
    }

    /// Command lines, when the call ran a shell command.
    pub fn command_lines(&self) -> impl Iterator<Item = &'a str> {
        self.call
            .command
            .as_deref()
            .into_iter()
            .flat_map(|command| command.split('\n'))
    }

    /// Primary file path, when applicable.
    #[must_use]
    pub fn path(&self) -> Option<&'a str> {
        self.call.path.as_deref()
    }

    /// Builds a structured diff preview capped at `max_lines`, keeping changed
    /// hunks with surrounding context and word-level segments.
    #[must_use]
    pub fn diff(&self, max_lines: usize) -> DiffPreview {
        let Some(diff) = &self.call.diff else {
            return DiffPreview::default();
        };
        diff_preview(diff, self.call.path.as_deref(), max_lines)
    }
}

/// Computes a structured diff preview with line hunks and word-level segments.
#[expect(
    clippy::too_many_lines,
    reason = "line hunking, word pairing, and truncation form one readable diff pass"
)]
#[must_use]
pub fn diff_preview(diff: &ToolDiff, call_path: Option<&str>, max_lines: usize) -> DiffPreview {
    let path = extra_diff_path(diff, call_path);
    let changes = TextDiff::from_lines(&diff.old_text, &diff.new_text);
    let total = changes.iter_all_changes().count();
    let mut lines: Vec<DiffLine> = Vec::new();
    let mut hunks: Vec<DiffHunk> = Vec::new();
    for group in changes.grouped_ops(3) {
        if lines.len() >= max_lines {
            break;
        }
        let old_start = group.first().map_or(0, |op| op.old_range().start);
        let new_start = group.first().map_or(0, |op| op.new_range().start);
        let old_len: usize = group.iter().map(|op| op.old_range().len()).sum();
        let new_len: usize = group.iter().map(|op| op.new_range().len()).sum();
        let mut raw: Vec<(DiffKind, String)> = Vec::new();
        for op in &group {
            for change in changes.iter_changes(op) {
                let kind = match change.tag() {
                    ChangeTag::Delete => DiffKind::Delete,
                    ChangeTag::Insert => DiffKind::Insert,
                    ChangeTag::Equal => DiffKind::Equal,
                };
                raw.push((kind, line_text(change.value())));
            }
        }
        let mut hunk_lines: Vec<DiffLine> = Vec::new();
        let mut index = 0;
        let mut stop = false;
        while index < raw.len() {
            if raw[index].0 == DiffKind::Equal {
                let text = raw[index].1.clone();
                if lines.len() >= max_lines {
                    stop = true;
                    break;
                }
                let line = DiffLine {
                    kind: DiffKind::Equal,
                    segments: full_segment(&text, DiffKind::Equal),
                    text,
                };
                lines.push(line.clone());
                hunk_lines.push(line);
                index += 1;
                continue;
            }
            let mut deletes: Vec<String> = Vec::new();
            let mut inserts: Vec<String> = Vec::new();
            while index < raw.len() && raw[index].0 != DiffKind::Equal {
                let (kind, text) = &raw[index];
                match kind {
                    DiffKind::Delete => deletes.push(text.clone()),
                    DiffKind::Insert => inserts.push(text.clone()),
                    DiffKind::Equal => {}
                }
                index += 1;
            }
            let (mut delete_lines, mut insert_lines) = paired_change_lines(&deletes, &inserts);
            delete_lines.append(&mut insert_lines);
            for line in delete_lines {
                if lines.len() >= max_lines {
                    stop = true;
                    break;
                }
                lines.push(line.clone());
                hunk_lines.push(line);
            }
            if stop {
                break;
            }
        }
        if !hunk_lines.is_empty() {
            hunks.push(DiffHunk {
                old_start,
                old_len,
                new_start,
                new_len,
                lines: hunk_lines,
            });
        }
        if stop {
            break;
        }
    }
    let omitted = total.saturating_sub(lines.len());
    DiffPreview {
        path,
        hunks,
        lines,
        omitted,
    }
}

/// Merges tool output with its streaming overlay, bounded for preview.
#[must_use]
pub fn tool_output_preview(
    view: &ThreadView,
    entry_id: &EntryId,
    call: &ToolCall,
) -> ToolOutputPreview {
    let mut output = call.output.clone().unwrap_or_default();
    if let Some(overlay) = view.overlay().get(entry_id) {
        output.push_str(overlay.text(DeltaKind::ToolOutput));
    }
    if output.is_empty() {
        return ToolOutputPreview::default();
    }
    let total = output.split('\n').count();
    let lines: Vec<String> = output
        .split('\n')
        .take(TOOL_OUTPUT_PREVIEW_LINES)
        .map(ToOwned::to_owned)
        .collect();
    let omitted = total.saturating_sub(TOOL_OUTPUT_PREVIEW_LINES);
    ToolOutputPreview {
        lines,
        omitted,
        truncated: call.truncated,
    }
}

fn paired_change_lines(deletes: &[String], inserts: &[String]) -> (Vec<DiffLine>, Vec<DiffLine>) {
    let paired = deletes.len().min(inserts.len());
    let mut delete_lines = Vec::with_capacity(deletes.len());
    let mut insert_lines = Vec::with_capacity(inserts.len());
    for index in 0..paired {
        let (old_segments, new_segments) = word_segments(&deletes[index], &inserts[index]);
        delete_lines.push(DiffLine {
            kind: DiffKind::Delete,
            text: deletes[index].clone(),
            segments: old_segments,
        });
        insert_lines.push(DiffLine {
            kind: DiffKind::Insert,
            text: inserts[index].clone(),
            segments: new_segments,
        });
    }
    for text in deletes.iter().skip(paired) {
        delete_lines.push(DiffLine {
            kind: DiffKind::Delete,
            text: text.clone(),
            segments: full_segment(text, DiffKind::Delete),
        });
    }
    for text in inserts.iter().skip(paired) {
        insert_lines.push(DiffLine {
            kind: DiffKind::Insert,
            text: text.clone(),
            segments: full_segment(text, DiffKind::Insert),
        });
    }
    (delete_lines, insert_lines)
}

fn word_segments(old: &str, new: &str) -> (Vec<DiffSegment>, Vec<DiffSegment>) {
    let changes = TextDiff::from_words(old, new);
    let mut old_segments = Vec::new();
    let mut new_segments = Vec::new();
    let mut old_offset = 0_usize;
    let mut new_offset = 0_usize;
    for change in changes.iter_all_changes() {
        let len = change.value().len();
        match change.tag() {
            ChangeTag::Equal => {
                push_segment(
                    &mut old_segments,
                    old_offset..old_offset + len,
                    DiffKind::Equal,
                );
                push_segment(
                    &mut new_segments,
                    new_offset..new_offset + len,
                    DiffKind::Equal,
                );
                old_offset += len;
                new_offset += len;
            }
            ChangeTag::Delete => {
                push_segment(
                    &mut old_segments,
                    old_offset..old_offset + len,
                    DiffKind::Delete,
                );
                old_offset += len;
            }
            ChangeTag::Insert => {
                push_segment(
                    &mut new_segments,
                    new_offset..new_offset + len,
                    DiffKind::Insert,
                );
                new_offset += len;
            }
        }
    }
    if old_offset < old.len() {
        push_segment(&mut old_segments, old_offset..old.len(), DiffKind::Equal);
    }
    if new_offset < new.len() {
        push_segment(&mut new_segments, new_offset..new.len(), DiffKind::Equal);
    }
    (old_segments, new_segments)
}

fn full_segment(text: &str, kind: DiffKind) -> Vec<DiffSegment> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![DiffSegment {
            range: 0..text.len(),
            kind,
        }]
    }
}

fn push_segment(segments: &mut Vec<DiffSegment>, range: Range<usize>, kind: DiffKind) {
    if range.is_empty() {
        return;
    }
    if let Some(last) = segments.last_mut()
        && last.kind == kind
        && last.range.end == range.start
    {
        last.range.end = range.end;
    } else {
        segments.push(DiffSegment { range, kind });
    }
}

fn line_text(raw: &str) -> String {
    let value = raw.strip_suffix('\n').unwrap_or(raw);
    value.strip_suffix('\r').unwrap_or(value).to_owned()
}

fn extra_diff_path(diff: &ToolDiff, call_path: Option<&str>) -> Option<String> {
    if diff.path.is_empty() || Some(diff.path.as_str()) == call_path {
        return None;
    }
    Some(diff.path.clone())
}
