//! Thread entries as styled lines.

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use similar::{ChangeTag, TextDiff};
use viz_client::protocol::{
    Body, CompactionStatus, Entry, EntryData, PlanContent, PlanStatus, RunEnd, StopReason,
    ToolCall, ToolCallStatus, ToolDiff, ToolPayload, TranscriptEntry,
};

use super::{markdown, theme};

/// Display choices the user toggles.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Show thinking in full rather than its first line.
    pub thinking: bool,
    /// Show complete tool output rather than a preview.
    pub tools: bool,
}

/// Output lines shown for a tool when collapsed.
const PREVIEW_LINES: usize = 6;
/// Output lines shown for a tool when expanded.
const EXPANDED_LINES: usize = 200;

/// A committed entry; empty when it has nothing to show.
pub fn entry(entry: &Entry, options: Options) -> Vec<Line<'static>> {
    let mut lines = body(entry, options);
    if let Some(size) = entry.full
        && !lines.is_empty()
    {
        lines.push(Line::styled(
            format!(
                "  … shortened by the server; the full entry is {}",
                bytes(size)
            ),
            theme::dim(),
        ));
    }
    lines
}

fn body(entry: &Entry, options: Options) -> Vec<Line<'static>> {
    match &entry.data {
        EntryData::Prompt { prompt } => prompt_lines(&prompt.display_text()),
        EntryData::Transcript(transcript) => self::transcript(transcript, options),
        EntryData::ToolUpdate { .. } => Vec::new(),
        EntryData::Run(end) => run_end(end),
        EntryData::Continued => vec![Line::styled("↻ continued on its own", theme::dim())],
        EntryData::Resumed => vec![Line::styled("↻ resumed", theme::dim())],
        EntryData::TaskResult { task, text } => {
            let mut lines = vec![Line::from(vec![
                Span::styled("◆ ", theme::accent()),
                Span::styled(format!("Result of {}", task.short()), theme::bold()),
            ])];
            lines.extend(indent(markdown::render(text, Style::new())));
            lines
        }
    }
}

/// A user prompt, marked so it stands out in scrollback.
pub fn prompt_lines(text: &str) -> Vec<Line<'static>> {
    text.trim_end()
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            Line::from(vec![
                Span::styled(if index == 0 { "› " } else { "  " }, theme::accent()),
                Span::styled(line.to_owned(), theme::user()),
            ])
        })
        .collect()
}

pub fn transcript(entry: &TranscriptEntry, options: Options) -> Vec<Line<'static>> {
    match &entry.body {
        Body::Text(segment) => markdown::render(&segment.text, Style::new()),
        Body::Thought(segment) => thought(&segment.text, options.thinking),
        Body::Media(media) => vec![Line::styled(
            format!(
                "[{} {}]",
                kind_label(media.block.kind),
                media.blob.as_ref().map_or("", |blob| blob.mime.as_str())
            ),
            theme::dim(),
        )],
        Body::Tool(tool) => self::tool(tool, options.tools),
        Body::Plan(plan) => plan_lines(&plan.content),
        Body::Compaction(compaction) => {
            let label = match compaction.status {
                CompactionStatus::InProgress => "Compacting context…".to_owned(),
                CompactionStatus::Completed => {
                    match (compaction.tokens_before, compaction.tokens_after) {
                        (Some(before), Some(after)) => {
                            format!("Compacted context ({} → {})", tokens(before), tokens(after))
                        }
                        _ => "Compacted context".to_owned(),
                    }
                }
                CompactionStatus::Failed => format!(
                    "Compaction failed{}",
                    compaction
                        .error
                        .as_deref()
                        .map(|error| format!(": {error}"))
                        .unwrap_or_default()
                ),
                CompactionStatus::Cancelled => "Compaction cancelled".to_owned(),
            };
            vec![Line::styled(format!("⟳ {label}"), theme::dim())]
        }
    }
}

const fn kind_label(kind: viz_client::protocol::ContentKind) -> &'static str {
    use viz_client::protocol::ContentKind;
    match kind {
        ContentKind::Image => "image",
        ContentKind::Audio => "audio",
        ContentKind::ResourceLink | ContentKind::Resource => "resource",
        ContentKind::Text | ContentKind::Other => "content",
    }
}

fn thought(text: &str, expanded: bool) -> Vec<Line<'static>> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if expanded {
        return markdown::render(text, theme::thinking())
            .into_iter()
            .map(|line| line.patch_style(theme::thinking()))
            .collect();
    }
    let first = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let first = first.trim().trim_matches('*').trim();
    vec![Line::from(vec![
        Span::styled("∴ ", theme::dim()),
        Span::styled(first.to_owned(), theme::thinking()),
    ])]
}

fn tool(tool: &ToolCall, expanded: bool) -> Vec<Line<'static>> {
    let (bullet, style) = match tool.status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => ("○ ", theme::warning()),
        ToolCallStatus::Completed => ("● ", theme::success()),
        ToolCallStatus::Failed => ("● ", theme::error()),
    };
    let mut header = vec![Span::styled(bullet, style)];
    header.extend(tool_header(tool));
    let mut lines = vec![Line::from(header)];
    let limit = if expanded {
        EXPANDED_LINES
    } else {
        PREVIEW_LINES
    };
    let diffs: Vec<&ToolDiff> = tool.diffs().collect();
    if !diffs.is_empty() {
        for diff in diffs {
            lines.extend(diff_lines(diff, if expanded { EXPANDED_LINES } else { 12 }));
        }
        return lines;
    }
    let output = match &tool.payload {
        ToolPayload::Read { .. } if !expanded && tool.status != ToolCallStatus::Failed => None,
        _ => tool.full_output_text(),
    };
    if let Some(output) = output {
        let output = tool.trim_output(&output);
        let output_style = if tool.status == ToolCallStatus::Failed {
            theme::error()
        } else {
            theme::dim()
        };
        lines.extend(preview(output, limit, output_style));
    }
    if let Some(exit) = &tool.exit
        && exit.code.is_some_and(|code| code != 0)
    {
        lines.push(Line::styled(
            format!("  exit {}", exit.code.unwrap_or_default()),
            theme::error(),
        ));
    }
    lines
}

/// The tool's title, with the command or paths it acts on.
fn tool_header(tool: &ToolCall) -> Vec<Span<'static>> {
    let title = Span::styled(tool.title.clone(), theme::bold());
    match &tool.payload {
        ToolPayload::Execute {
            command: Some(command),
            ..
        } if tool.title.trim() != command.trim() => vec![
            Span::styled("$ ", theme::dim()),
            Span::styled(first_line(command), theme::bold()),
        ],
        ToolPayload::Search {
            matches,
            query: Some(_),
        } if !matches.is_empty() => vec![
            title,
            Span::styled(format!("  {} matches", matches.len()), theme::dim()),
        ],
        _ => vec![title],
    }
}

fn first_line(text: &str) -> String {
    let mut lines = text.trim().lines();
    let first = lines.next().unwrap_or_default().to_owned();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

/// The last `limit` lines of `output`, indented under the tool.
fn preview(output: &str, limit: usize, style: Style) -> Vec<Line<'static>> {
    let lines: Vec<&str> = output.lines().collect();
    let skipped = lines.len().saturating_sub(limit);
    let mut out = Vec::new();
    if skipped > 0 {
        out.push(Line::styled(
            format!("  … {skipped} earlier lines (ctrl+o to expand)"),
            theme::dim(),
        ));
    }
    out.extend(
        lines[skipped..]
            .iter()
            .map(|line| Line::styled(format!("  {}", line.replace('\t', "    ")), style)),
    );
    out
}

fn diff_lines(diff: &ToolDiff, limit: usize) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(vec![
        Span::raw("  "),
        Span::styled(diff.path.clone(), theme::accent()),
        Span::styled(format!(" +{}", diff.added), theme::added()),
        Span::styled(format!(" -{}", diff.removed), theme::removed()),
    ])];
    let old = diff.old_text.as_deref().unwrap_or("");
    let text_diff = TextDiff::from_lines(old, &diff.new_text);
    let mut shown = 0;
    let mut hidden = 0;
    for (index, group) in text_diff.grouped_ops(2).iter().enumerate() {
        if index > 0 && shown < limit {
            lines.push(Line::styled("  ┈", theme::dim()));
        }
        for op in group {
            for change in text_diff.iter_changes(op) {
                if shown >= limit {
                    hidden += 1;
                    continue;
                }
                shown += 1;
                let (sign, style, number) = match change.tag() {
                    ChangeTag::Delete => ("-", theme::removed(), change.old_index()),
                    ChangeTag::Insert => ("+", theme::added(), change.new_index()),
                    ChangeTag::Equal => (" ", theme::dim(), change.new_index()),
                };
                let number = number.map_or(String::new(), |number| {
                    (number + 1 + diff.skip as usize).to_string()
                });
                let text = change
                    .value()
                    .trim_end_matches(['\n', '\r'])
                    .replace('\t', "    ");
                lines.push(Line::from(vec![
                    Span::styled(format!("  {number:>4} "), theme::dim()),
                    Span::styled(format!("{sign} {text}"), style),
                ]));
            }
        }
    }
    if hidden > 0 {
        lines.push(Line::styled(
            format!("  … {hidden} more lines (ctrl+o to expand)"),
            theme::dim(),
        ));
    }
    lines
}

fn plan_lines(content: &PlanContent) -> Vec<Line<'static>> {
    match content {
        PlanContent::Items { entries } => {
            let mut lines = vec![Line::styled("Plan", theme::bold())];
            lines.extend(entries.iter().map(|entry| {
                let (mark, style) = match entry.status {
                    PlanStatus::Pending => ("☐ ", Style::new()),
                    PlanStatus::InProgress => ("◐ ", theme::warning()),
                    PlanStatus::Completed => ("☑ ", theme::dim()),
                };
                Line::from(vec![
                    Span::styled(format!("  {mark}"), style),
                    Span::styled(entry.content.clone(), style),
                ])
            }));
            lines
        }
        PlanContent::Markdown { text, .. } => {
            let mut lines = vec![Line::styled("Plan", theme::bold())];
            lines.extend(indent(markdown::render(text, Style::new())));
            lines
        }
    }
}

fn run_end(end: &RunEnd) -> Vec<Line<'static>> {
    if let Some(error) = &end.error {
        return vec![Line::styled(format!("✗ {error}"), theme::error())];
    }
    match &end.stop_reason {
        Some(StopReason::Cancelled | StopReason::Interrupted) => {
            vec![Line::styled("Interrupted", theme::dim())]
        }
        Some(StopReason::Steered) => vec![Line::styled("Steered", theme::dim())],
        Some(StopReason::MaxTokens) => {
            vec![Line::styled(
                "Stopped: output limit reached",
                theme::warning(),
            )]
        }
        Some(StopReason::MaxTurnRequests) => {
            vec![Line::styled(
                "Stopped: turn request limit reached",
                theme::warning(),
            )]
        }
        Some(StopReason::Refusal) => vec![Line::styled("The model refused", theme::warning())],
        Some(StopReason::Error) => vec![Line::styled("✗ The run failed", theme::error())],
        Some(StopReason::EndTurn | StopReason::Other(_)) | None => Vec::new(),
    }
}

fn indent(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|mut line| {
            line.spans.insert(0, Span::raw("  "));
            line
        })
        .collect()
}

/// A byte size such as `2.4 MB`.
fn bytes(size: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "display only")]
    let value = size as f64;
    if size >= 1_000_000 {
        format!("{:.1} MB", value / 1_000_000.0)
    } else if size >= 1_000 {
        format!("{:.0} KB", value / 1_000.0)
    } else {
        format!("{size} bytes")
    }
}

/// A token count such as `12.3k`.
pub fn tokens(count: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "display only")]
    let value = count as f64;
    if count >= 1_000_000 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", value / 1_000.0)
    } else {
        count.to_string()
    }
}
