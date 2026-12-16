//! Shared transcript presentation: tool-call labels, bounded diff previews,
//! tool-output previews, and turn outcome labels used by every frontend.

use similar::{ChangeTag, TextDiff};
use viz_protocol::{ThreadRef, ToolCall, ToolDiff, ToolKind, ToolStatus, TurnOutcome};

/// Maximum lines of tool output shown in a transcript preview.
pub const TOOL_OUTPUT_PREVIEW_LINES: usize = 16;

/// Kind of one line in a [`DiffPreview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    /// Added line.
    Insert,
    /// Removed line.
    Delete,
    /// Unchanged context line.
    Equal,
}

/// One line of a [`ToolDiff`] with its change kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    /// Whether the line was added, removed, or unchanged.
    pub kind: DiffKind,
    /// Line text without its trailing newline.
    pub text: String,
}

/// Bounded diff preview for a tool call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffPreview {
    /// Display path when it adds information beyond the tool call's path.
    pub path: Option<String>,
    /// Included lines, in original order.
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
            crate::short_thread_id(&self.child.thread_id)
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
        format!("@{}", crate::short_thread_id(&self.child.thread_id))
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

    /// Builds a diff preview capped at `max_lines`, keeping changed hunks
    /// with surrounding context instead of a flat file prefix.
    #[must_use]
    pub fn diff(&self, max_lines: usize) -> DiffPreview {
        let Some(diff) = &self.call.diff else {
            return DiffPreview::default();
        };
        let path = extra_diff_path(diff, self.call.path.as_deref());
        let changes = TextDiff::from_lines(&diff.old_text, &diff.new_text);
        let total = changes.iter_all_changes().count();
        let mut lines = Vec::new();
        'groups: for op in changes.grouped_ops(3).iter().flatten() {
            for change in changes.iter_changes(op) {
                if lines.len() >= max_lines {
                    break 'groups;
                }
                let raw = change.value();
                let value = raw.strip_suffix('\n').unwrap_or(raw);
                let value = value.strip_suffix('\r').unwrap_or(value);
                let kind = match change.tag() {
                    ChangeTag::Delete => DiffKind::Delete,
                    ChangeTag::Insert => DiffKind::Insert,
                    ChangeTag::Equal => DiffKind::Equal,
                };
                lines.push(DiffLine {
                    kind,
                    text: value.to_owned(),
                });
            }
        }
        let omitted = total.saturating_sub(lines.len());
        DiffPreview {
            path,
            lines,
            omitted,
        }
    }
}

fn extra_diff_path(diff: &ToolDiff, call_path: Option<&str>) -> Option<String> {
    if diff.path.is_empty() || Some(diff.path.as_str()) == call_path {
        return None;
    }
    Some(diff.path.clone())
}
