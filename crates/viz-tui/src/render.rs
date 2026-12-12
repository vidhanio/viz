use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use similar::{ChangeTag, TextDiff};
use viz_client::protocol::{
    PlanContent, PlanStatus, StopReason, SubagentInfo, ToolCall, ToolDiff, ToolPayload,
};
use viz_transcript::{
    SessionMessageRow, TimelineItem, ToolBadge,
    present::{self, describe_tool},
};

use super::{markdown, theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub thinking: bool,
    pub tools: bool,
}

const PREVIEW_LINES: usize = 6;
const EXPANDED_LINES: usize = 200;

pub fn item(
    item: &TimelineItem,
    options: Options,
    cwd: Option<&str>,
    subagents: &[SubagentInfo],
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = body(item, options, cwd, subagents, width);
    if let Some((_, size)) = item.partial_entry()
        && !lines.is_empty()
    {
        lines.push(Line::styled(
            format!("  {}", present::shortened_entry(size)),
            theme::dim(),
        ));
    }
    lines
}

pub fn reactions(
    transcript: &viz_transcript::Transcript,
    item: &TimelineItem,
) -> Option<Line<'static>> {
    let labels: Vec<_> = transcript
        .reactions(item)
        .map(present::reaction_label)
        .collect();
    (!labels.is_empty()).then(|| Line::styled(format!("  {}", labels.join("  ")), theme::dim()))
}

fn body(
    item: &TimelineItem,
    options: Options,
    cwd: Option<&str>,
    subagents: &[SubagentInfo],
    width: u16,
) -> Vec<Line<'static>> {
    match item {
        TimelineItem::User(user) => {
            let attachments: Vec<(String, String)> = user
                .prompt
                .attachments()
                .map(|att| (att.name, att.mime))
                .collect();
            let mut lines =
                prompt_lines_with_attachments(&user.prompt.display_text(), &attachments);
            if let Some(label) = present::prompt_cause_label(user) {
                lines.insert(0, Line::styled(format!("  {label}"), theme::dim()));
            }
            lines
        }
        TimelineItem::Text { text, .. } => markdown::render(text, Style::new(), width),
        TimelineItem::Thinking { text, .. } => thought(text, options.thinking, width),
        TimelineItem::Tool(tool_row) => tool(
            &tool_row.record,
            tool_row.status,
            options.tools,
            cwd,
            subagents,
        ),
        TimelineItem::Plan(plan) => plan_lines(&plan.content, width),
        TimelineItem::Compaction(compaction) => compaction_line(compaction),
        TimelineItem::Media(media) => media_line(media),
        TimelineItem::SessionMessage(message) => session_message_lines(message, subagents, width),
        TimelineItem::Continued { resumed, .. } => vec![Line::styled(
            if *resumed {
                "↻ resumed"
            } else {
                "↻ continued on its own"
            },
            theme::dim(),
        )],
        TimelineItem::TaskResult(result) => task_lines(result, width),
        TimelineItem::Notice { text, .. } => {
            vec![Line::styled(format!("✗ {text}"), theme::error())]
        }
        TimelineItem::TurnStatus {
            stop_reason, text, ..
        } => {
            vec![Line::styled(text.clone(), stop_style(stop_reason))]
        }
        TimelineItem::TurnEnd(_) => Vec::new(),
    }
}

fn compaction_line(compaction: &viz_transcript::CompactionRow) -> Vec<Line<'static>> {
    let label = present::format_compaction_label(
        compaction.status,
        compaction.tokens_before,
        compaction.tokens_after,
        compaction.error.as_deref(),
    );
    vec![Line::styled(format!("⟳ {label}"), theme::dim())]
}

fn media_line(media: &viz_transcript::MediaRow) -> Vec<Line<'static>> {
    let detail = media.blob.as_ref().map_or_else(String::new, |blob| {
        format!(" · {} · {}", blob.mime, present::format_bytes(blob.size))
    });
    vec![Line::styled(
        format!("[{}{detail}]", kind_label(media.block.kind)),
        theme::dim(),
    )]
}

fn session_message_lines(
    message: &SessionMessageRow,
    subagents: &[SubagentInfo],
    width: u16,
) -> Vec<Line<'static>> {
    let heading = present::format_session_message_heading(message, subagents);
    let mut lines = vec![Line::from(vec![
        Span::styled("⇄ ", theme::accent()),
        Span::styled(heading, theme::bold()),
    ])];
    if !message.text.trim().is_empty() {
        lines.extend(indent(markdown::render(
            message.text.trim(),
            Style::new(),
            width.saturating_sub(2).max(1),
        )));
    }
    lines
}

fn task_lines(result: &viz_transcript::TaskResultRow, width: u16) -> Vec<Line<'static>> {
    let heading = result.outcome.as_ref().map_or_else(
        || format!("Result of {}", result.thread.short()),
        |outcome| {
            format!(
                "{} {}",
                outcome.title,
                present::delegation_status(outcome.status)
            )
        },
    );
    let mut lines = vec![Line::from(vec![
        Span::styled("◆ ", theme::accent()),
        Span::styled(heading, theme::bold()),
    ])];
    lines.extend(indent(markdown::render(
        &result.detail,
        Style::new(),
        width.saturating_sub(2).max(1),
    )));
    lines
}

fn stop_style(stop_reason: &StopReason) -> Style {
    match stop_reason {
        StopReason::EndTurn
        | StopReason::MaxTokens
        | StopReason::MaxTurnRequests
        | StopReason::Refusal
        | StopReason::Error => theme::warning(),
        StopReason::Cancelled
        | StopReason::Interrupted
        | StopReason::Steered
        | StopReason::Other(_) => theme::dim(),
    }
}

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

const fn kind_label(kind: viz_client::protocol::ContentKind) -> &'static str {
    use viz_client::protocol::ContentKind;
    match kind {
        ContentKind::Image => "image",
        ContentKind::Audio => "audio",
        ContentKind::ResourceLink | ContentKind::Resource => "resource",
        ContentKind::Text | ContentKind::Other => "content",
    }
}

fn thought(text: &str, expanded: bool, width: u16) -> Vec<Line<'static>> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if expanded {
        return markdown::render(text, theme::thinking(), width)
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

fn tool(
    tool: &ToolCall,
    status: ToolBadge,
    expanded: bool,
    cwd: Option<&str>,
    subagents: &[SubagentInfo],
) -> Vec<Line<'static>> {
    let Some(blocks) = theme::tinted() else {
        let (bullet, style) = match status {
            ToolBadge::Pending | ToolBadge::Running => ("○ ", theme::warning()),
            ToolBadge::Done => ("● ", theme::success()),
            ToolBadge::Failed => ("● ", theme::error()),
            ToolBadge::Abandoned => ("○ ", theme::dim()),
        };
        let mut header = vec![Span::styled(bullet, style)];
        header.extend(tool_header(tool, cwd));
        let mut lines = vec![Line::from(header)];
        lines.extend(tool_body(tool, status, expanded, subagents));
        return lines;
    };
    let background = match status {
        ToolBadge::Pending | ToolBadge::Running | ToolBadge::Abandoned => blocks.pending,
        ToolBadge::Done => blocks.success,
        ToolBadge::Failed => blocks.error,
    };
    let mut lines = vec![Line::from(tool_header(tool, cwd))];
    lines.extend(tool_body(tool, status, expanded, subagents));
    panel(lines, background)
}

fn tool_body(
    tool: &ToolCall,
    status: ToolBadge,
    expanded: bool,
    subagents: &[SubagentInfo],
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for session_id in tool.sessions() {
        lines.push(Line::styled(
            format!(
                "  ↳ {}",
                present::format_session_reference(session_id, subagents)
            ),
            theme::accent(),
        ));
    }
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
    let output = if matches!(tool.payload, ToolPayload::Read { .. })
        && !expanded
        && status != ToolBadge::Failed
    {
        None
    } else {
        tool.full_output_text()
    };
    if let Some(output) = output {
        let output = tool.trim_output(&output);
        let output_style = if status == ToolBadge::Failed {
            theme::error()
        } else {
            theme::dim()
        };
        lines.extend(preview(output, limit, expanded, output_style));
    }
    if let Some(exit) = tool.exit_status()
        && exit.code.is_some_and(|code| code != 0)
    {
        lines.push(Line::styled(
            format!("  exit {}", exit.code.unwrap_or_default()),
            theme::error(),
        ));
    }
    lines
}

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
    if let Some(change) = present::file_change_label(&diff.change, None) {
        lines[0]
            .spans
            .push(Span::styled(format!(" ({change})"), theme::dim()));
    }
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

pub fn patch(file: &viz_client::protocol::GitFileDiff) -> impl Iterator<Item = Line<'static>> {
    use viz_client::{git::PatchLineKind, protocol::GitDiffLineKind};

    viz_client::git::patch_lines(file).into_iter().map(|line| {
        let style = match line.kind {
            PatchLineKind::File => theme::bold(),
            PatchLineKind::Metadata => theme::dim(),
            PatchLineKind::Hunk => theme::accent(),
            PatchLineKind::Text(GitDiffLineKind::Add) => theme::added(),
            PatchLineKind::Text(GitDiffLineKind::Remove) => theme::removed(),
            PatchLineKind::Text(GitDiffLineKind::Context) => Style::new(),
        };
        let text = line.text.strip_suffix('\r').unwrap_or(&line.text);
        Line::styled(format!("  {}", text.replace('\t', "    ")), style)
    })
}

fn plan_lines(content: &PlanContent, width: u16) -> Vec<Line<'static>> {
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
            lines.extend(indent(markdown::render(
                text,
                Style::new(),
                width.saturating_sub(2).max(1),
            )));
            lines
        }
        PlanContent::Removed => Vec::new(),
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
