//! The live region: the unfinished tail of the turn, then status, requests,
//! the editor, suggestions, and the footer.

use std::time::Instant;

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr as _;
use viz_client::protocol::{RequestBody, WorktreeTarget, question_fields};

use super::{
    app::{Agent, App, CompletionKind, Standing, request_choices},
    osc,
    picker::truncate,
    render, theme,
    transcript::Tail,
    wrap,
};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Suggestions shown at once.
const SUGGESTIONS: usize = 8;
/// Queued inputs listed above the editor.
const QUEUED: usize = 3;

/// The region's lines, each at most `width` wide, and the cursor.
pub fn region(app: &mut App, width: u16, height: u16) -> (Vec<Line<'static>>, Option<(u16, u16)>) {
    let mut bottom: Vec<Line<'static>> = Vec::new();
    let mut cursor = None;

    bottom.extend(status(app, width));
    bottom.extend(agents(app, width));
    bottom.extend(queued(app, width));
    bottom.extend(request(app, width));

    if let Some(pick) = &app.pick {
        let (lines, (row, column)) = (pick.lines(width), pick.cursor());
        bottom.push(rule(width, theme::dim()));
        cursor = Some((offset(&bottom) + row, column));
        bottom.extend(lines);
    } else {
        let typing = app.answering.is_none()
            || app
                .request()
                .zip(app.answering.as_ref())
                .is_some_and(|(request, answering)| {
                    request_choices(request, answering.field).is_none()
                });
        let thinking = app.current_value("thought_level");
        bottom.push(rule(width, theme::thinking_level(thinking.as_deref())));
        let (lines, (row, column)) = editor(app, width);
        if typing {
            cursor = Some((offset(&bottom) + row, column));
        }
        bottom.extend(lines);
        bottom.push(rule(width, theme::thinking_level(thinking.as_deref())));
        bottom.extend(completion(app, width));
    }
    bottom.extend(footer(app, width));

    let budget = usize::from(height.saturating_sub(1)).saturating_sub(bottom.len());
    let mut tail = tail(app, width);
    if tail.len() > budget {
        tail.drain(..tail.len() - budget);
    }
    let shift = u16::try_from(tail.len()).unwrap_or(u16::MAX);
    tail.extend(bottom);
    (tail, cursor.map(|(row, column)| (row + shift, column)))
}

fn offset(lines: &[Line<'_>]) -> u16 {
    u16::try_from(lines.len()).unwrap_or(u16::MAX)
}

fn rule(width: u16, style: Style) -> Line<'static> {
    Line::styled("─".repeat(usize::from(width)), style)
}

/// The submitted prompt and the turn's unfinished entries, wrapped.
fn tail(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(prompt) = &app.pending_prompt {
        lines.push(Line::default());
        lines.extend(render::prompt_lines(prompt));
    }
    // Final entries still fetching their full content come first.
    let outgoing = app
        .outbox
        .iter()
        .map(|outgoing| Tail::Committed(&outgoing.entry));
    for row in outgoing.chain(app.transcript.tail()) {
        let rendered = match row {
            Tail::Committed(entry) => render::entry(entry, app.options),
            Tail::Live(entry) => render::transcript(entry, app.options),
        };
        if !rendered.is_empty() {
            lines.push(Line::default());
            lines.extend(rendered);
        }
    }
    if !lines.is_empty() {
        lines.push(Line::default());
    }
    wrap::lines(&lines, width)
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

fn agents(app: &App, width: u16) -> Vec<Line<'static>> {
    let agents = app.agents();
    let waiting: Vec<&Agent> = agents
        .iter()
        .filter(|agent| matches!(agent.standing, Standing::Waiting(_)))
        .collect();
    let running: Vec<&Agent> = agents
        .iter()
        .filter(|agent| matches!(agent.standing, Standing::Working | Standing::Queued))
        .collect();
    let mut lines = Vec::new();
    if !waiting.is_empty() {
        let hint = " · /agents";
        let (prefix, detail) = if waiting.len() == 1 {
            let reason = match waiting[0].standing {
                Standing::Waiting(osc::Blocked::Permission) => "needs approval",
                _ => "has a question",
            };
            ("◆ ", format!("{} · {reason}", waiting[0].title))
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
        let has_task = running.iter().any(|agent| agent.task.is_some());
        let hint = if has_task {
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

fn queued(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(state) = &app.state else {
        return Vec::new();
    };
    let mut lines: Vec<Line<'static>> = state
        .queue
        .iter()
        .take(QUEUED)
        .map(|input| {
            let text = input.prompt.display_text();
            Line::from(vec![
                Span::styled("↳ ", theme::dim()),
                Span::styled(
                    truncate(&text, usize::from(width).saturating_sub(2)),
                    theme::dim(),
                ),
            ])
        })
        .collect();
    if state.queue.len() > QUEUED {
        lines.push(Line::styled(
            format!("  +{} more queued", state.queue.len() - QUEUED),
            theme::dim(),
        ));
    }
    if !lines.is_empty() {
        lines.push(Line::styled("  alt+↑ to edit the last", theme::dim()));
    }
    lines
}

fn request(app: &App, width: u16) -> Vec<Line<'static>> {
    let (Some(request), Some(answering)) = (app.request(), app.answering.as_ref()) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let choices = request_choices(request, answering.field);
    match &request.body {
        RequestBody::Permission { title, .. } => {
            lines.push(Line::from(vec![
                Span::styled("◆ ", theme::warning()),
                Span::styled("Allow ", theme::bold()),
                Span::styled(title.clone(), theme::bold()),
                Span::styled("?", theme::bold()),
            ]));
        }
        RequestBody::Question { message, schema } => {
            lines.push(Line::from(vec![
                Span::styled("◆ ", theme::warning()),
                Span::styled(message.clone(), theme::bold()),
            ]));
            let fields: Vec<_> = question_fields(schema)
                .into_iter()
                .filter(|field| field.kind != viz_client::protocol::FieldKind::Unsupported)
                .collect();
            if let Some(field) = fields.get(answering.field) {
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
            }
        }
    }
    if let Some(choices) = &choices {
        for (index, label) in choices.labels.iter().enumerate() {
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
            lines.push(Line::from(vec![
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
            ]));
        }
    }
    if let Some(error) = &answering.error {
        lines.push(Line::styled(format!("  {error}"), theme::error()));
    }
    let hint = match (&request.body, &choices) {
        (RequestBody::Permission { .. }, _) => "↑↓ choose · enter confirm · esc interrupt",
        (_, Some(choices)) if choices.multiple => {
            "↑↓ move · space toggle · enter confirm · esc decline"
        }
        (_, Some(_)) => "↑↓ choose · enter confirm · esc decline",
        (_, None) => "type an answer · enter confirm · esc decline",
    };
    lines.push(Line::styled(format!("  {hint}"), theme::dim()));
    wrap::lines(&lines, width)
}

fn editor(app: &mut App, width: u16) -> (Vec<Line<'static>>, (u16, u16)) {
    let text_width = width.saturating_sub(2).max(1);
    app.editor_width = text_width;
    if app.editor.is_empty() {
        let placeholder = if app.thread.is_none() {
            "Ask anything · / for commands · @ for files"
        } else if app.working() {
            "Queue a follow-up · alt+enter to interrupt and send"
        } else {
            "Reply · / for commands · @ for files"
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
    let lines = layout
        .rows
        .iter()
        .enumerate()
        .map(|(index, range)| {
            Line::from(vec![
                Span::styled(if index == 0 { "› " } else { "  " }, theme::accent()),
                Span::raw(text[range.clone()].to_owned()),
            ])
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
    completion
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(SUGGESTIONS)
        .map(|(index, item)| {
            let selected = index == completion.selected;
            let prefix = match completion.kind {
                CompletionKind::Command => "/",
                CompletionKind::File { .. } => "@",
                CompletionKind::Skill { .. } => "$",
            };
            let label = format!("{prefix}{}", item.label);
            let pad = (label_width + 1).saturating_sub(label.width());
            let room = usize::from(width).saturating_sub(label_width + 4);
            let mut detail = item.detail.clone();
            if let Some(hint) = item
                .command
                .as_ref()
                .and_then(|command| command.hint.clone())
            {
                detail = format!("{hint} · {detail}");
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
        })
        .collect()
}

/// Where the thread runs: its directory, branch, and uncommitted changes.
fn location(app: &App) -> Vec<Span<'static>> {
    let directory = app
        .state
        .as_ref()
        .map(|state| state.cwd.clone())
        .or_else(|| app.settings.project.clone())
        .unwrap_or_else(|| app.ctx.cwd.display().to_string());
    let directory = std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty() && directory.starts_with(home.as_str()))
        .map_or_else(
            || directory.clone(),
            |home| format!("~{}", &directory[home.len()..]),
        );
    let pending = app
        .settings
        .worktree
        .as_ref()
        .filter(|_| app.state.is_none());
    let branch = app
        .git
        .as_ref()
        .and_then(|git| git.branch.clone())
        .or_else(|| {
            app.state
                .as_ref()
                .and_then(|state| state.worktree.as_ref())
                .and_then(|worktree| worktree.branch.clone())
        })
        .or_else(|| match pending {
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
            app.workspace
                .as_ref()?
                .projects
                .iter()
                .find(|candidate| candidate.path == project)?
                .branch
                .clone()
        });
    let mut left = vec![Span::styled(directory, theme::dim())];
    if let Some(branch) = branch {
        left.push(Span::styled(format!(" ⎇ {branch}"), theme::dim()));
    }
    if let Some(changes) = app
        .git
        .as_ref()
        .map(|git| &git.changes)
        .filter(|changes| !changes.files.is_empty())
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

fn footer(app: &App, width: u16) -> Vec<Line<'static>> {
    let left = location(app);
    let child = app
        .summary()
        .is_some_and(|summary| summary.parent.is_some());
    let title = app.title().map_or_else(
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
    );
    let first = spread(left, vec![Span::styled(title, theme::dim())], width);

    let second_left = if let Some((notice, until)) = &app.notice
        && Instant::now() < *until
    {
        vec![Span::styled(notice.clone(), theme::warning())]
    } else {
        let harness = app.harness().map(|harness| harness.name.clone());
        let access = app
            .state
            .as_ref()
            .map(|state| state.access.current.label.clone())
            .or_else(|| app.settings.access.as_ref().map(|mode| mode.label.clone()));
        let parts: Vec<String> = [
            child.then(|| "subagent (/parent)".to_owned()),
            harness,
            app.current_value("model"),
            app.current_value("thought_level"),
            access,
        ]
        .into_iter()
        .flatten()
        .collect();
        vec![Span::styled(parts.join(" · "), theme::dim())]
    };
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
    if let Some(cost) = &app.cost {
        let amount = cost
            .amount
            .as_f64()
            .map_or_else(|| cost.amount.to_string(), |amount| format!("{amount:.2}"));
        let cost = if cost.currency == "USD" {
            format!("${amount}")
        } else {
            format!("{amount} {}", cost.currency)
        };
        if !right.is_empty() {
            right.push(Span::styled(" · ", theme::dim()));
        }
        right.push(Span::styled(cost, theme::dim()));
    }
    vec![first, spread(second_left, right, width)]
}

/// `left` and `right` on one line, the left cut to fit.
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
