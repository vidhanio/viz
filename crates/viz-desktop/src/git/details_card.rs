//! Adaptive, flat thread details floating persistently at the top-right corner
//! of the main chat area.

use std::{collections::HashSet, time::Duration};

use rune::{El, col, text};
use rune_kit::{HoverCard, Placement, Progress, SidebarHeader};
use viz_client::protocol::{TaskStatus, ThreadId, ThreadStatus, ThreadSummary};

use crate::{
    app::Desktop,
    effects::git::Request,
    model::{
        AgentStanding, Item, child_link, delegated_task, first_non_empty_line,
        git::{self, CARD_WIDTH, Density},
        local_child, spawned_subagent, subagent_title, thread_title,
    },
    theme::{RADIUS_CARD, S12, Theme},
    ui,
    update::{GitMsg, Msg, TimelineMsg},
};

pub const ANCHOR: &str = "thread-details-trigger";

/// Renders the persistent floating thread details card pinned to the top-right
/// of the main chat area with [`S12`] padding, or `None` when closed.
pub fn card(s: &Desktop, t: &'static Theme, layer: &mut Vec<El>) -> Option<El> {
    let id = s.model.selection.selected?;
    if !s.model.panels.details_open {
        return None;
    }
    let height = (s.model.panels.window_height - 108.0).max(100.0);
    let density = git::density(height);
    let sections = [
        workspace(s, density, t),
        subagents(s, id, t, layer),
        usage(s, t),
        version_control(s, id, density, t, layer),
    ];
    let mut body = col().w_full();
    for (i, item) in sections.into_iter().flatten().enumerate() {
        if i > 0 {
            body = body.child(ui::rule(t).key(format!("details-rule-{i}")));
        }
        body = body.child(item);
    }
    let body = rune_kit::popover::fit_scroll(body)
        .key("thread-details-scroll")
        .scroll_anchor()
        .max_h(height);
    let frost = t.surface_raised.alpha(if t.k.dark { 0.84 } else { 0.88 });
    Some(
        col()
            .key("thread-details-card")
            .pin(None, Some(S12), Some(S12), None)
            .paint_order(25)
            .w(CARD_WIDTH)
            .radius(RADIUS_CARD)
            .backdrop_blur(14.0)
            .fill(frost)
            .shadow(
                2.0,
                6.0,
                rune::Color::BLACK.alpha(if t.k.dark { 0.24 } else { 0.08 }),
            )
            .shadow(
                8.0,
                24.0,
                rune::Color::BLACK.alpha(if t.k.dark { 0.42 } else { 0.14 }),
            )
            .clip_rounded(RADIUS_CARD)
            .motion(crate::motion::SETTLE)
            .transition(crate::motion::popover(-crate::motion::TRAVEL_DRAWER))
            .child(body),
    )
}

fn workspace(s: &Desktop, density: Density, t: &Theme) -> Option<El> {
    if density == Density::Essential {
        return None;
    }
    let state = s.model.thread_state()?;
    let path = state.cwd.clone();
    let environment = s.model.connection.environment.as_deref().unwrap_or("local");
    let (title, detail) = if density == Density::Full {
        (environment, Some(path.as_str()))
    } else {
        (path.as_str(), None)
    };
    let mut workspace = ui::list_row("workspace-path", title)
        .leading_icon(&ui::FOLDER)
        .trailing(ui::lead(rune::icon(&ui::COPY, 14.0).color(t.muted), 18.0));
    if let Some(detail) = detail {
        workspace = workspace.subtitle(detail);
    }
    Some(section(
        "Workspace",
        [workspace
            .on_press_tx(move |s: &mut Desktop, tx| {
                s.dispatch(Msg::Timeline(TimelineMsg::CopyText(path.clone())), tx);
            })
            .build(t)],
        t,
    ))
}

fn version_control(
    s: &Desktop,
    id: viz_client::protocol::ThreadId,
    density: Density,
    t: &'static Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    let project = s.model.project()?;
    let mut rows = Vec::new();
    if !project.git {
        let path = project.path.clone();
        rows.push(
            ui::list_row("initialize-git", "Initialize Git")
                .leading_icon(&ui::GIT_BRANCH_PLUS)
                .disabled(!s.model.connected() || s.model.busy() || s.model.git.busy)
                .on_press_tx(move |s: &mut Desktop, tx| {
                    super::dispatch(s, GitMsg::Request(Request::Init(path.clone())), tx);
                })
                .build(t),
        );
    } else if let Some(status) = &s.model.git.status {
        if density != Density::Essential {
            rows.extend(super::toolbar::thread(s, t, layer));
        }
        rows.push(super::branch_picker::view(s, t, layer));
        if let Some(pr) = s
            .model
            .summary(id)
            .and_then(|summary| summary.pull_request.as_ref())
            .filter(|pr| status.branch.as_deref() == Some(&pr.head))
        {
            rows.push(super::pr_row::view(s, pr, t, layer));
        }
        if density == Density::Full
            || (density == Density::Compact && (git::dirty(status) || s.model.git.busy))
        {
            rows.push(super::actions::view(s, status, t, layer));
        }
        if git::dirty(status) || !s.model.transcript().items.is_empty() {
            rows.push(
                ui::list_row("git-changes", "Changes")
                    .leading_icon(&ui::FILE_DIFF)
                    .trailing(super::diff_panel::stat(status.stats, t))
                    .on_press_tx(|s: &mut Desktop, tx| {
                        super::dispatch(s, GitMsg::ToggleDiff, tx);
                    })
                    .build(t),
            );
        }
    } else {
        rows.push(
            text("Waiting for Git status…")
                .font(t.small)
                .color(t.muted)
                .padding(8.0),
        );
    }
    Some(section("Version Control", rows, t))
}

#[expect(
    clippy::too_many_lines,
    reason = "merges tool calls, task records, and local child threads in one ordered section"
)]
fn subagents(s: &Desktop, id: ThreadId, t: &Theme, layer: &mut Vec<El>) -> Option<El> {
    let m = &s.model;
    let transcript = m.transcript();
    let tools = transcript
        .displayed_history()
        .iter()
        .chain(&transcript.acp_partial)
        .rev()
        .filter_map(|item| match item {
            Item::Tool(tool) if spawned_subagent(tool) => Some(tool),
            _ => None,
        });
    let is_local = |environment: Option<&str>| {
        environment.is_none_or(|env| Some(env) == m.connection.environment.as_deref())
    };
    let mut tasks = HashSet::new();
    let mut local_threads = HashSet::new();
    let mut rows = Vec::new();
    for tool in tools {
        let task = delegated_task(m, tool);
        if task.is_some_and(|task| !tasks.insert(task.id.as_str())) {
            continue;
        }
        if let Some((thread, env)) = child_link(tool, task)
            && is_local(env)
            && !local_threads.insert(thread)
        {
            continue;
        }
        let child = local_child(m, tool, task);
        let title = subagent_title(tool, task, child);
        let title = if title.is_empty() {
            "Delegated task"
        } else {
            title
        };
        let standing = AgentStanding::of(m, tool, task);
        let target = child_link(tool, task)
            .filter(|_| task.is_none_or(|task| task.reachable))
            .map(|(thread, env)| (thread, env.map(str::to_owned)));
        let item = SubagentRow {
            key: format!("details-{id}-{}", tool.key),
            title,
            standing,
            subtitle: task_preview(task),
            target,
            child,
            environment: child_link(tool, task).and_then(|(_, env)| env),
        }
        .build(s, t, layer);
        rows.push(task_controls(s, item, task, t));
    }
    for task in m.tasks().iter().filter(|task| task.parent == id) {
        if tasks.contains(task.id.as_str()) {
            continue;
        }
        if let Some(thread) = task.thread
            && is_local(Some(&task.environment))
            && !local_threads.insert(thread)
        {
            continue;
        }
        let target = task
            .thread
            .filter(|_| task.reachable)
            .map(|thread| (thread, Some(task.environment.clone())));
        let row = SubagentRow {
            key: format!("details-{id}-task-{}", task.id),
            title: &task.title,
            standing: AgentStanding::from_task(task),
            subtitle: task_preview(Some(task)),
            target,
            child: task
                .thread
                .filter(|_| is_local(Some(&task.environment)))
                .and_then(|thread| m.summary(thread)),
            environment: Some(&task.environment),
        }
        .build(s, t, layer);
        rows.push(task_controls(s, row, Some(task), t));
    }
    for child in m.cache().threads().filter(|child| {
        child.parent == Some(id)
            && is_local(child.parent_environment.as_deref())
            && !local_threads.contains(&child.id)
            && !child.lifecycle.archived
    }) {
        let standing = match child.status {
            ThreadStatus::Working => AgentStanding::Working,
            ThreadStatus::Failed => AgentStanding::Failed,
            ThreadStatus::Idle => AgentStanding::Done,
        };
        rows.push(
            SubagentRow {
                key: format!("details-{id}-thread-{}", child.id),
                title: thread_title(child),
                standing,
                subtitle: None,
                target: Some((child.id, None)),
                child: Some(child),
                environment: None,
            }
            .build(s, t, layer),
        );
    }
    (!rows.is_empty()).then(|| section("Subagents", rows, t))
}

struct SubagentRow<'a> {
    key: String,
    title: &'a str,
    standing: AgentStanding,
    subtitle: Option<&'a str>,
    target: Option<(ThreadId, Option<String>)>,
    child: Option<&'a ThreadSummary>,
    environment: Option<&'a str>,
}

impl SubagentRow<'_> {
    fn build(self, s: &Desktop, t: &Theme, layer: &mut Vec<El>) -> El {
        let ink = match self.standing {
            AgentStanding::Working => t.accent,
            AgentStanding::Failed => t.danger,
            AgentStanding::Done => t.success,
            AgentStanding::Queued | AgentStanding::Stopped | AgentStanding::Unreachable => t.muted,
        };
        let mark = self
            .child
            .map_or(&ui::BOT, |child| ui::harness_icon(&child.harness));
        let mut row = ui::list_row(&self.key, self.title)
            .leading_icon(mark)
            .trailing(text(self.standing.word()).font(t.micro).color(ink));
        let branch = self.child.and_then(|child| {
            child
                .worktree
                .as_ref()
                .and_then(|worktree| worktree.branch.as_deref())
                .or_else(|| {
                    s.model
                        .cache()
                        .project(child.project.as_deref()?)?
                        .branch
                        .as_deref()
                })
        });
        if let Some(subtitle) = branch.or(self.subtitle) {
            row = row.subtitle(subtitle);
        }
        if let Some((thread, environment)) = self.target {
            row = row.on_press_tx(move |s: &mut Desktop, tx| {
                s.widgets.subagent_hover = None;
                s.dispatch(
                    Msg::Timeline(TimelineMsg::OpenThreadLink {
                        thread,
                        environment: environment.clone(),
                    }),
                    tx,
                );
            });
        }
        let hovered = s.widgets.subagent_hover.as_deref() == Some(self.key.as_str());
        let key = self.key.clone();
        let trigger = row
            .build(t)
            .hover_delays(Duration::from_millis(450), Duration::ZERO)
            .on_hover_change(move |s: &mut Desktop, inside, _| {
                if inside {
                    s.widgets.subagent_hover = Some(key.clone());
                } else if s.widgets.subagent_hover.as_deref() == Some(key.as_str()) {
                    s.widgets.subagent_hover = None;
                }
            });
        let mut card = HoverCard::new(format!("{}-preview", self.key))
            .trigger(trigger)
            .placement(Placement::Left)
            .open(hovered);
        if hovered {
            let body = self.child.map_or_else(
                || {
                    col()
                        .w(240.0)
                        .padding(8.0)
                        .gap(6.0)
                        .child(
                            text(self.title)
                                .font(t.panel_row)
                                .color(t.text_strong)
                                .wrap(),
                        )
                        .child(text(self.standing.word()).font(t.small).color(ink))
                        .children(
                            self.environment
                                .map(|env| text(env).font(t.small).color(t.muted)),
                        )
                        .children(self.subtitle.map(|summary| {
                            text(summary)
                                .font(t.small)
                                .color(t.muted)
                                .wrap()
                                .max_lines(3)
                        }))
                },
                |child| crate::sidebar::thread_preview(s, child, crate::theme::now_ms(), t),
            );
            card = card.child(body.a11y_hidden());
        }
        card.build(&t.overlay, layer)
    }
}

fn task_preview(task: Option<&viz_client::protocol::Task>) -> Option<&str> {
    let task = task?;
    task.error
        .as_deref()
        .or(task.result.as_deref())
        .and_then(first_non_empty_line)
}

fn task_controls(
    s: &Desktop,
    item: El,
    task: Option<&viz_client::protocol::Task>,
    t: &Theme,
) -> El {
    let Some(task) = task.filter(|task| {
        task.reachable && matches!(task.status, TaskStatus::Queued | TaskStatus::Running)
    }) else {
        return item;
    };
    let id = task.id.clone();
    rune::row()
        .key(format!("subagent-task-{id}"))
        .w_full()
        .center_y()
        .child(item.grow(1.0).shrink().min_w(0.0))
        .child(
            rune_kit::IconButton::new(&ui::STOP)
                .help("Cancel task")
                .variant(rune_kit::IconButtonVariant::GhostMuted)
                .control_size(crate::theme::Size::Micro.kit())
                .disabled(!s.model.connected())
                .on_press_tx(move |s: &mut Desktop, tx| {
                    s.dispatch(Msg::Timeline(TimelineMsg::CancelTask(id.clone())), tx);
                })
                .build(&t.k),
        )
}

fn usage(s: &Desktop, t: &Theme) -> Option<El> {
    let usage = s.model.thread_state()?.usage.as_ref()?;
    if usage.size == 0 {
        return None;
    }
    let bar = Progress::new(Some(crate::theme::fraction(usage.used, usage.size)))
        .label(format!("{} / {} tokens", usage.used, usage.size))
        .build(&t.k);
    Some(section(
        "Context Window",
        [col().w_full().px(8.0).py(4.0).child(bar)],
        t,
    ))
}

fn section(label: &str, rows: impl IntoIterator<Item = El>, t: &Theme) -> El {
    col()
        .key(label)
        .w_full()
        .padding(8.0)
        .child(
            SidebarHeader::new(label)
                .build(&t.k)
                .key(format!("details-{label}")),
        )
        .children(rows)
}
