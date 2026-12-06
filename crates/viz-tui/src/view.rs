use std::time::Instant;

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr as _;
use viz_client::protocol::{RequestBody, RequestBodyView, WorktreeTarget, question_fields};
use viz_transcript::present;

use super::{
    app::{Agent, Answering, App, Standing, request_choices},
    editor::Trigger,
    markdown,
    picker::truncate,
    render,
    terminal::{RenderedRow, encode_rows},
    theme, wrap,
};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SUGGESTIONS: usize = 8;

pub struct Document {
    pub rows: Vec<RenderedRow>,
    pub cursor: Option<(usize, u16)>,
}

pub fn document(app: &mut App, width: u16) -> Document {
    let cwd = app.state.as_ref().map(|state| state.cwd.clone());
    let mut rows = app.transcript.render_rows(
        width,
        app.options,
        cwd.as_deref(),
        super::transcript::Render::Live(app.pending_prompt.as_deref()),
    );

    let mut bottom: Vec<Line<'static>> = Vec::new();
    let mut cursor: Option<(usize, u16)> = None;

    bottom.extend(status(app, width));
    bottom.extend(setup_failure(app, width));
    bottom.extend(agents(app, width));
    bottom.extend(request(app, width));

    if let Some(pick) = &app.pick {
        let (lines, (row, column)) = (pick.lines(width), pick.cursor());
        bottom.push(rule(width, theme::dim()));
        cursor = Some((bottom.len() + usize::from(row), column));
        bottom.extend(lines);
    } else {
        let typing = app.answering.is_none()
            || app
                .request()
                .zip(app.answering.as_ref())
                .is_some_and(|(_, answering)| {
                    request_choices(&answering.body, answering.field).is_none()
                });
        let thinking =
            super::app::options::current_value(app, viz_client::protocol::OptionRole::Thinking);
        bottom.extend(queued(app, width));
        bottom.extend(attachments_strip(app, width));
        bottom.push(rule(width, theme::thinking_level(thinking.as_deref())));
        let (lines, (row, column)) = editor(app, width);
        if typing {
            cursor = Some((bottom.len() + usize::from(row), column));
        }
        bottom.extend(lines);
        bottom.push(rule(width, theme::thinking_level(thinking.as_deref())));
        bottom.extend(completion(app, width));
    }
    bottom.extend(footer(app, width));

    let bottom_rows = encode_rows(&bottom, width);
    if !rows.is_empty() && !bottom_rows.is_empty() {
        rows.push(RenderedRow::blank());
    }
    let shift = rows.len();
    rows.extend(bottom_rows);
    Document {
        rows,
        cursor: cursor.map(|(row, column)| (row + shift, column)),
    }
}

pub fn final_transcript(app: &mut App, width: u16) -> Vec<RenderedRow> {
    let cwd = app.state.as_ref().map(|state| state.cwd.clone());
    app.transcript.render_rows(
        width,
        app.options,
        cwd.as_deref(),
        super::transcript::Render::Committed,
    )
}

fn rule(width: u16, style: Style) -> Line<'static> {
    Line::styled("─".repeat(usize::from(width)), style)
}

fn status(app: &App, width: u16) -> Vec<Line<'static>> {
    let spinner = SPINNER[app.frame % SPINNER.len()];
    let line = if let Some(reason) = &app.offline {
        Line::from(vec![
            Span::styled(format!("{spinner} "), theme::warning()),
            Span::styled(format!("Reconnecting · {reason}"), theme::warning()),
        ])
    } else if app.launching {
        Line::from(vec![
            Span::styled(format!("{spinner} "), theme::accent()),
            Span::styled("Starting thread…", theme::dim()),
        ])
    } else if app.working() && app.request().is_none() {
        let label = app.transcript.running_tool().unwrap_or("Working");
        let elapsed = app
            .run_started
            .map_or(0, |at| Instant::now().duration_since(at).as_secs());
        let elapsed = if elapsed >= 60 {
            format!("{}m {}s", elapsed / 60, elapsed % 60)
        } else {
            format!("{elapsed}s")
        };
        let hint = format!(" · {elapsed} · esc to interrupt");
        let room = usize::from(width).saturating_sub(hint.width() + 2);
        Line::from(vec![
            Span::styled(format!("{spinner} "), theme::accent()),
            Span::styled(truncate(label, room), theme::accent()),
            Span::styled(hint, theme::dim()),
        ])
    } else {
        return Vec::new();
    };
    vec![line]
}

fn setup_failure(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(failure) = app
        .state
        .as_ref()
        .and_then(|state| state.setup_failure.as_ref())
    else {
        return Vec::new();
    };
    let heading = present::setup_failure_heading(failure.reason);
    let detail = failure.detail.replace('\n', " ");
    let detail = detail.trim();
    let hint = " · run `viz thread retry-setup`";
    let room = usize::from(width).saturating_sub(heading.width() + hint.width() + 5);
    let mut spans = vec![
        Span::styled("! ", theme::error()),
        Span::styled(heading.to_owned(), theme::error()),
    ];
    if !detail.is_empty() {
        spans.push(Span::styled(" · ", theme::dim()));
        spans.push(Span::styled(truncate(detail, room), theme::dim()));
    }
    spans.push(Span::styled(hint, theme::dim()));
    vec![Line::from(spans)]
}

fn agents(app: &App, width: u16) -> Vec<Line<'static>> {
    let agents = super::app::agents::agents(app);
    let waiting: Vec<&Agent> = agents
        .iter()
        .filter(|agent| agent.standing == Standing::Question)
        .collect();
    let running: Vec<&Agent> = agents
        .iter()
        .filter(|agent| matches!(agent.standing, Standing::Working | Standing::Queued))
        .collect();
    let mut lines = Vec::new();
    if !waiting.is_empty() {
        let hint = " · /agents";
        let (prefix, detail) = if waiting.len() == 1 {
            ("◆ ", format!("{} · has a question", waiting[0].title))
        } else {
            let titles: Vec<&str> = waiting.iter().map(|agent| agent.title.as_str()).collect();
            (
                "◆ ",
                format!("{} subagents waiting: {}", waiting.len(), titles.join(", ")),
            )
        };
        let room = usize::from(width).saturating_sub(prefix.width() + hint.width());
        lines.push(Line::from(vec![
            Span::styled(prefix, theme::warning()),
            Span::styled(truncate(&detail, room), theme::warning()),
            Span::styled(hint, theme::dim()),
        ]));
    }
    if !running.is_empty() {
        let spinner = SPINNER[app.frame % SPINNER.len()];
        let prefix = format!("{spinner} ");
        let has_delegation = running.iter().any(|agent| agent.delegated);
        let hint = if has_delegation {
            " · /agents · /cancel"
        } else {
            " · /agents"
        };
        let label = if running.len() == 1 {
            let verb = if running[0].standing == Standing::Queued {
                "Subagent queued"
            } else {
                "Subagent"
            };
            format!("{verb}: {}", running[0].title)
        } else {
            let titles: Vec<&str> = running.iter().map(|agent| agent.title.as_str()).collect();
            format!("{} subagents: {}", running.len(), titles.join(", "))
        };
        let room = usize::from(width).saturating_sub(prefix.width() + hint.width());
        lines.push(Line::from(vec![
            Span::styled(prefix, theme::accent()),
            Span::styled(truncate(&label, room), theme::dim()),
            Span::styled(hint, theme::dim()),
        ]));
    }
    lines
}

fn request(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(request) = app.request() else {
        return Vec::new();
    };
    if let RequestBodyView::Deferred { message_preview } = &request.body {
        return deferred_request(app, message_preview);
    }
    let Some(answering) = app.answering.as_ref() else {
        return Vec::new();
    };
    let choices = request_choices(&answering.body, answering.field);
    let RequestBody::Question { message, schema } = &answering.body;
    let mut lines = vec![Line::from(vec![
        Span::styled("◆ ", theme::warning()),
        Span::styled(message.clone(), theme::bold()),
    ])];
    lines.extend(request_fields(answering, schema));
    if let Some(choices) = &choices {
        lines.extend(choice_lines(choices, answering));
    }
    if let Some(error) = &answering.error {
        lines.push(Line::styled(format!("  {error}"), theme::error()));
    }
    lines.push(Line::styled(
        format!("  {}", choice_hint(choices.as_ref())),
        theme::dim(),
    ));
    wrap::lines(&lines, width)
}

fn deferred_request(app: &App, preview: &str) -> Vec<Line<'static>> {
    let hint = if app.request_loading() {
        format!("{} Loading question…", SPINNER[app.frame % SPINNER.len()])
    } else {
        "Couldn’t load the question · press Enter to retry".to_owned()
    };
    vec![
        Line::from(vec![
            Span::styled("◆ ", theme::warning()),
            Span::styled(preview.to_owned(), theme::bold()),
        ]),
        Line::styled(format!("  {hint}"), theme::dim()),
    ]
}

fn request_fields(answering: &Answering, schema: &serde_json::Value) -> Vec<Line<'static>> {
    let fields: Vec<_> = question_fields(schema)
        .into_iter()
        .filter(|field| field.kind != viz_client::protocol::FieldKind::Unsupported)
        .collect();
    let Some(field) = fields.get(answering.field) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let mut spans = vec![Span::styled(format!("  {}", field.title), theme::accent())];
    if fields.len() > 1 {
        spans.push(Span::styled(
            format!("  ({} of {})", answering.field + 1, fields.len()),
            theme::dim(),
        ));
    }
    lines.push(Line::from(spans));
    if let Some(description) = field.description {
        lines.push(Line::styled(format!("  {description}"), theme::dim()));
    }
    lines
}

fn choice_lines(
    choices: &super::app::requests::Choices,
    answering: &Answering,
) -> Vec<Line<'static>> {
    choices
        .labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let selected = index == answering.selected;
            let mark = if choices.multiple {
                if answering.chosen.contains(&choices.values[index]) {
                    "◉ "
                } else {
                    "○ "
                }
            } else {
                ""
            };
            Line::from(vec![
                Span::styled(if selected { "› " } else { "  " }, theme::accent()),
                Span::styled(format!("{}. {mark}", index + 1), theme::dim()),
                Span::styled(
                    label.clone(),
                    if selected {
                        theme::selected()
                    } else {
                        Style::new()
                    },
                ),
            ])
        })
        .collect()
}

const fn choice_hint(choices: Option<&super::app::requests::Choices>) -> &'static str {
    match choices {
        Some(choices) if choices.multiple => "↑↓ move · space toggle · enter confirm · esc decline",
        Some(_) => "↑↓ choose · enter confirm · esc decline",
        None => "type an answer · enter confirm · esc decline",
    }
}

fn editor(app: &mut App, width: u16) -> (Vec<Line<'static>>, (u16, u16)) {
    let text_width = width.saturating_sub(2).max(1);
    app.editor_width = text_width;
    if app.editor.is_empty() {
        let placeholder = if !app.attachments.is_empty() {
            "Add a message or press enter to send attachments"
        } else if app.thread.is_none() {
            "Ask anything · / commands · @ files · $ skills · ^ models · & threads"
        } else if app.working() {
            "Steer · enter interrupts the turn to send"
        } else {
            "Reply · / commands · @ files · $ skills · ^ models · & threads"
        };
        return (
            vec![Line::from(vec![
                Span::styled("› ", theme::accent()),
                Span::styled(truncate(placeholder, usize::from(text_width)), theme::dim()),
            ])],
            (0, 2),
        );
    }
    let layout = app.editor.layout(usize::from(text_width));
    let text = app.editor.text();
    let mentions = app.editor.mention_ranges();
    let outline = viz_draft_markdown::Outline::parse(text, &mentions);
    let lines = layout
        .rows
        .iter()
        .enumerate()
        .map(|(index, range)| {
            let mut spans = vec![Span::styled(
                if index == 0 { "› " } else { "  " },
                theme::accent(),
            )];
            spans.extend(markdown::style_editor_row(
                text,
                range.clone(),
                &outline,
                &mentions,
            ));
            Line::from(spans)
        })
        .collect();
    let (row, column) = layout.cursor;
    (
        lines,
        (
            u16::try_from(row).unwrap_or(u16::MAX),
            u16::try_from(column + 2).unwrap_or(u16::MAX),
        ),
    )
}

fn queued(app: &App, width: u16) -> Vec<Line<'static>> {
    let queue = super::app::queue::queue(app);
    if queue.is_empty() {
        return Vec::new();
    }
    let room = usize::from(width).saturating_sub(4);
    let mut lines: Vec<Line<'static>> = queue
        .iter()
        .map(|input| {
            let text = input.text.replace('\n', " ");
            Line::from(vec![
                Span::styled("  ⧗ ", theme::dim()),
                Span::styled(truncate(&text, room), theme::dim()),
            ])
        })
        .collect();
    let footer = if app.state.as_ref().is_some_and(|state| state.held) {
        "    held after an interrupt · run `viz thread release-queue` or send a message".to_owned()
    } else {
        app.state
            .as_ref()
            .and_then(|state| state.capacity.as_ref())
            .map_or_else(
                || "    queued until the turn stops · alt+↑ edit · /queue".to_owned(),
                |wait| {
                    format!(
                        "    waiting for {} capacity · alt+↑ edit · /queue",
                        wait.group
                    )
                },
            )
    };
    lines.push(Line::from(Span::styled(footer, theme::dim())));
    lines
}

fn attachments_strip(app: &App, width: u16) -> Vec<Line<'static>> {
    if app.attachments.is_empty() {
        return Vec::new();
    }
    let items: Vec<String> = app
        .attachments
        .iter()
        .map(|att| {
            format!(
                "📎 {} ({})",
                att.name,
                present::format_bytes(att.bytes.len() as u64)
            )
        })
        .collect();
    let hint = " · /detach";
    let room = usize::from(width).saturating_sub(hint.width() + 2);
    vec![Line::from(vec![
        Span::raw("  "),
        Span::styled(truncate(&items.join("  "), room), theme::accent()),
        Span::styled(hint, theme::dim()),
    ])]
}

fn completion(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(completion) = &app.completion else {
        return Vec::new();
    };
    let start = completion
        .selected
        .saturating_sub(SUGGESTIONS - 1)
        .min(completion.items.len().saturating_sub(SUGGESTIONS));
    let label_width = completion
        .items
        .iter()
        .map(|item| item.label.width())
        .max()
        .unwrap_or(0)
        .min(32)
        + 2;
    let mut lines: Vec<Line<'static>> = completion
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(SUGGESTIONS)
        .map(|(index, item)| completion_line(completion, item, index, label_width, width))
        .collect();
    if completion.items.len() > SUGGESTIONS {
        lines.push(Line::styled(
            format!("  {}/{}", completion.selected + 1, completion.items.len()),
            theme::dim(),
        ));
    }
    lines
}

fn completion_line(
    completion: &crate::completion::Completion,
    item: &crate::completion::Suggestion,
    index: usize,
    label_width: usize,
    width: u16,
) -> Line<'static> {
    let selected = index == completion.selected;
    let effective_thinking = if selected {
        item.effective_thinking(completion.thinking)
    } else {
        item.matched_thinking
    };
    let thinking_suffix = effective_thinking
        .and_then(|idx| item.thinking_levels.get(idx))
        .map(|level| format!(" · {}", level.label))
        .unwrap_or_default();
    let label = format!(
        "{}{}{thinking_suffix}",
        completion.trigger.sigil(),
        item.label
    );
    let pad = (label_width + 1).saturating_sub(label.width());
    let room = usize::from(width).saturating_sub(label.width() + pad + 2);
    let mut detail = item.detail.clone();
    if let Some(hint) = item.command_hint() {
        detail = format!("{hint} · {detail}");
    }
    if selected && completion.trigger == Trigger::Model && !item.thinking_levels.is_empty() {
        if detail.is_empty() {
            "←→ thinking".clone_into(&mut detail);
        } else {
            detail = format!("{detail} · ←→ thinking");
        }
    }
    Line::from(vec![
        Span::styled(if selected { "› " } else { "  " }, theme::accent()),
        Span::styled(
            label,
            if selected {
                theme::selected()
            } else {
                theme::accent()
            },
        ),
        Span::raw(" ".repeat(pad)),
        Span::styled(truncate(&detail, room), theme::dim()),
    ])
}

fn location(app: &App) -> Vec<Span<'static>> {
    let directory = short_directory(app);
    let mut left = vec![Span::styled(directory, theme::dim())];
    if let Some(branch) = git_branch(app) {
        left.push(Span::styled(format!(" ⎇ {branch}"), theme::dim()));
    }
    if let Some(changes) = app
        .git
        .as_ref()
        .map(|git| &git.changes)
        .filter(|changes| !changes.is_empty())
    {
        left.push(Span::styled(
            format!(" +{}", changes.stats.added),
            theme::added(),
        ));
        left.push(Span::styled(
            format!(" -{}", changes.stats.removed),
            theme::removed(),
        ));
    }
    left
}

fn short_directory(app: &App) -> String {
    let directory = app
        .state
        .as_ref()
        .map(|state| state.cwd.clone())
        .or_else(|| app.settings.project.clone())
        .unwrap_or_else(|| app.ctx.cwd.display().to_string());
    let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
        return directory;
    };
    if !app.ctx.same_host {
        return directory;
    }
    let Ok(relative) = std::path::Path::new(&directory).strip_prefix(home) else {
        return directory;
    };
    std::path::Path::new("~")
        .join(relative)
        .display()
        .to_string()
}

fn git_branch(app: &App) -> Option<String> {
    let pending = super::app::options::launch_checkout(app).filter(|_| app.state.is_none());
    app.git
        .as_ref()
        .and_then(|git| git.branch.clone())
        .or_else(|| {
            app.state
                .as_ref()
                .and_then(|state| state.worktree.as_ref())
                .and_then(|worktree| worktree.branch.clone())
        })
        .or_else(|| match &pending {
            Some(WorktreeTarget::New { .. }) => Some("new worktree".to_owned()),
            Some(WorktreeTarget::Existing { path }) => Some(path.clone()),
            Some(WorktreeTarget::Local) | None => None,
        })
        .or_else(|| {
            let project = app
                .state
                .as_ref()
                .and_then(|state| state.project.clone())
                .or_else(|| app.settings.project.clone())?;
            app.workspace.as_ref()?.project(&project)?.branch.clone()
        })
}

fn footer(app: &App, width: u16) -> Vec<Line<'static>> {
    let first = spread(
        location(app),
        vec![Span::styled(footer_title(app), theme::dim())],
        width,
    );
    vec![first, spread(footer_status(app), footer_right(app), width)]
}

fn footer_title(app: &App) -> String {
    let child = app
        .summary()
        .is_some_and(|summary| summary.parent.is_some());
    app.title().map_or_else(
        || {
            if app.thread.is_some() {
                String::new()
            } else {
                "new thread".to_owned()
            }
        },
        |title| {
            if child {
                format!("↳ {title}")
            } else {
                title.to_owned()
            }
        },
    )
}

fn footer_status(app: &App) -> Vec<Span<'static>> {
    if let Some((notice, until)) = &app.notice
        && Instant::now() < *until
    {
        return vec![Span::styled(notice.clone(), theme::warning())];
    }
    let child = app
        .summary()
        .is_some_and(|summary| summary.parent.is_some());
    let harness = app.harness().map(|harness| harness.name.clone());
    let env = (app.environments.len() > 1 || !app.ctx.same_host)
        .then(|| format!("@{}", app.ctx.environment));
    let parts: Vec<String> = [
        child.then(|| "subagent (/parent)".to_owned()),
        env,
        harness,
        super::app::options::current_value(app, viz_client::protocol::OptionRole::Model),
        super::app::options::current_value(app, viz_client::protocol::OptionRole::Thinking),
    ]
    .into_iter()
    .flatten()
    .collect();
    vec![Span::styled(parts.join(" · "), theme::dim())]
}

fn footer_right(app: &App) -> Vec<Span<'static>> {
    let mut right = Vec::new();
    if let Some(usage) = app.state.as_ref().and_then(|state| state.usage)
        && usage.size > 0
    {
        let percent = usage.used.saturating_mul(100) / usage.size;
        let style = match percent {
            ..70 => theme::dim(),
            70..90 => theme::warning(),
            _ => theme::error(),
        };
        right.push(Span::styled(
            format!("{percent}% of {}", render::tokens(usage.size)),
            style,
        ));
    }
    if let Some(cost) = app.cost.as_ref().and_then(present::format_cost) {
        if !right.is_empty() {
            right.push(Span::styled(" · ", theme::dim()));
        }
        right.push(Span::styled(cost, theme::dim()));
    }
    right
}

fn spread(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: u16) -> Line<'static> {
    let width = usize::from(width);
    let right_width: usize = right.iter().map(Span::width).sum();
    let room = width.saturating_sub(right_width + usize::from(right_width > 0) * 2);
    let mut spans = Vec::new();
    let mut used = 0;
    for span in left {
        let remaining = room.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        let content = truncate(&span.content, remaining);
        used += content.width();
        spans.push(Span::styled(content, span.style));
    }
    if right_width > 0 && right_width <= width {
        spans.push(Span::raw(" ".repeat(width - used - right_width)));
        spans.extend(right);
    }
    Line::from(spans)
}
