//! Thread entries as styled lines.

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use similar::{ChangeTag, TextDiff};
use viz_client::{
    present::{self, describe_tool},
    protocol::{
        Body, Entry, EntryData, PlanContent, PlanStatus, RunEnd, StopReason, ToolCall,
        ToolCallStatus, ToolDiff, ToolPayload, TranscriptEntry,
    },
};

use super::{markdown, theme};

/// Display choices the user toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
pub fn entry(entry: &Entry, options: Options, cwd: Option<&str>) -> Vec<Line<'static>> {
    let mut lines = body(entry, options, cwd);
    if let Some(size) = entry.full
        && !lines.is_empty()
    {
        lines.push(Line::styled(
            format!(
                "  … shortened by the server; the full entry is {}",
                present::format_bytes(size)
            ),
            theme::dim(),
        ));
    }
    lines
}

fn body(entry: &Entry, options: Options, cwd: Option<&str>) -> Vec<Line<'static>> {
    match &entry.data {
        EntryData::Prompt { prompt } => {
            let attachments: Vec<(String, String)> = prompt
                .attachments()
                .map(|att| (att.name, att.mime))
                .collect();
            prompt_lines_with_attachments(&prompt.display_text(), &attachments)
        }
        EntryData::Transcript(transcript) => self::transcript(transcript, options, cwd),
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

/// A user prompt, marked so it stands out in scrollback: a tinted panel where
/// the terminal allows.
pub fn prompt_lines(text: &str) -> Vec<Line<'static>> {
    prompt_lines_with_attachments(text, &[])
}

fn prompt_lines_with_attachments(
    text: &str,
    attachments: &[(String, String)],
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = text
        .trim_end()
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            Line::from(vec![
                Span::styled(if index == 0 { "› " } else { "  " }, theme::accent()),
                Span::styled(line.to_owned(), theme::user()),
            ])
        })
        .collect();
    if !attachments.is_empty() {
        let mut spans = vec![Span::raw("  ")];
        for (index, (name, mime)) in attachments.iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled("  ", theme::dim()));
            }
            spans.push(Span::styled(format!("📎 {name}"), theme::accent()));
            if !mime.is_empty() {
                spans.push(Span::styled(format!(" ({mime})"), theme::dim()));
            }
        }
        lines.push(Line::from(spans));
    }
    match theme::tinted() {
        Some(blocks) => panel(lines, blocks.user),
        None => lines,
    }
}

/// `lines` on a `background` panel, a cell in from its left edge and a row in
/// from its top and bottom.
fn panel(lines: Vec<Line<'static>>, background: Color) -> Vec<Line<'static>> {
    let style = Style::new().bg(background);
    let pad = || Line::default().style(style);
    std::iter::once(pad())
        .chain(lines.into_iter().map(|mut line| {
            line.spans.insert(0, Span::raw(" "));
            line.style(style)
        }))
        .chain(std::iter::once(pad()))
        .collect()
}

pub fn transcript(
    entry: &TranscriptEntry,
    options: Options,
    cwd: Option<&str>,
) -> Vec<Line<'static>> {
    match &entry.body {
        Body::Text(segment) => markdown::render(&segment.text, Style::new()),
        Body::Thought(segment) => thought(&segment.text, options.thinking),
        Body::Media(media) => {
            let detail = media.blob.as_ref().map_or_else(String::new, |blob| {
                format!(" · {} · {}", blob.mime, present::format_bytes(blob.size))
            });
            vec![Line::styled(
                format!("[{}{detail}]", kind_label(media.block.kind)),
                theme::dim(),
            )]
        }
        Body::Tool(tool) => self::tool(tool, options.tools, cwd),
        Body::Plan(plan) => plan_lines(&plan.content),
        Body::Compaction(compaction) => {
            let label = present::format_compaction_label(
                compaction.status,
                compaction.tokens_before,
                compaction.tokens_after,
                compaction.error.as_deref(),
            );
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

/// A tool call: on a panel tinted by its status where the terminal allows,
/// else marked with a colored bullet.
fn tool(tool: &ToolCall, expanded: bool, cwd: Option<&str>) -> Vec<Line<'static>> {
    let Some(blocks) = theme::tinted() else {
        let (bullet, style) = match tool.status {
            ToolCallStatus::Pending | ToolCallStatus::InProgress => ("○ ", theme::warning()),
            ToolCallStatus::Completed => ("● ", theme::success()),
            ToolCallStatus::Failed => ("● ", theme::error()),
        };
        let mut header = vec![Span::styled(bullet, style)];
        header.extend(tool_header(tool, cwd));
        let mut lines = vec![Line::from(header)];
        lines.extend(tool_body(tool, expanded));
        return lines;
    };
    let background = match tool.status {
        ToolCallStatus::Pending | ToolCallStatus::InProgress => blocks.pending,
        ToolCallStatus::Completed => blocks.success,
        ToolCallStatus::Failed => blocks.error,
    };
    let mut lines = vec![Line::from(tool_header(tool, cwd))];
    lines.extend(tool_body(tool, expanded));
    panel(lines, background)
}

/// A tool's diffs or output, and a failing exit code.
fn tool_body(tool: &ToolCall, expanded: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let limit = if expanded {
        EXPANDED_LINES
    } else {
        PREVIEW_LINES
    };
    let diffs: Vec<&ToolDiff> = tool.diffs().collect();
    if !diffs.is_empty() {
        for diff in diffs {
            lines.extend(diff_lines(
                diff,
                if expanded { EXPANDED_LINES } else { 12 },
                expanded,
            ));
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
        lines.extend(preview(output, limit, expanded, output_style));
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

/// The tool's canonical header, styled with verb, target, and optional line
/// range.
fn tool_header(tool: &ToolCall, cwd: Option<&str>) -> Vec<Span<'static>> {
    let pres = describe_tool(tool, cwd);
    let mut spans = vec![Span::styled(pres.verb, theme::bold())];
    if let Some(target) = pres.target {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(target, theme::bold()));
    }
    if let Some(range) = pres.line_range {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(range, theme::dim()));
    }
    spans
}

/// The last `limit` lines of `output`, indented under the tool.
fn preview(output: &str, limit: usize, expanded: bool, style: Style) -> Vec<Line<'static>> {
    let lines: Vec<&str> = output.lines().collect();
    let skipped = lines.len().saturating_sub(limit);
    let mut out = Vec::new();
    if skipped > 0 {
        let note = if expanded {
            format!("  … {skipped} earlier lines")
        } else {
            format!("  … {skipped} earlier lines (ctrl+o to expand)")
        };
        out.push(Line::styled(note, theme::dim()));
    }
    out.extend(
        lines[skipped..]
            .iter()
            .map(|line| Line::styled(format!("  {}", line.replace('\t', "    ")), style)),
    );
    out
}

fn diff_lines(diff: &ToolDiff, limit: usize, expanded: bool) -> Vec<Line<'static>> {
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
        let note = if expanded {
            format!("  … {hidden} more lines")
        } else {
            format!("  … {hidden} more lines (ctrl+o to expand)")
        };
        lines.push(Line::styled(note, theme::dim()));
    }
    lines
}

/// A unified patch from `git diff`, colored by line kind.
pub fn patch(text: &str) -> Vec<Line<'static>> {
    text.lines()
        .map(|line| {
            let style = if line.starts_with("diff --git") {
                theme::bold()
            } else if line.starts_with("@@") {
                theme::accent()
            } else if line.starts_with("+++") || line.starts_with("---") {
                theme::dim()
            } else if line.starts_with('+') {
                theme::added()
            } else if line.starts_with('-') {
                theme::removed()
            } else if line.starts_with(' ') {
                Style::new()
            } else {
                theme::dim()
            };
            Line::styled(format!("  {}", line.replace('\t', "    ")), style)
        })
        .collect()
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
    let Some(reason) = &end.stop_reason else {
        return Vec::new();
    };
    let Some(label) = present::format_stop_reason(reason) else {
        return Vec::new();
    };
    match reason {
        StopReason::Cancelled | StopReason::Interrupted | StopReason::Steered => {
            vec![Line::styled(label, theme::dim())]
        }
        StopReason::MaxTokens | StopReason::MaxTurnRequests | StopReason::Refusal => {
            vec![Line::styled(label, theme::warning())]
        }
        StopReason::Error => vec![Line::styled(format!("✗ {label}"), theme::error())],
        StopReason::EndTurn | StopReason::Other(_) => Vec::new(),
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

/// A token count such as `12.3k`.
pub fn tokens(count: u64) -> String {
    present::format_tokens(count)
}
