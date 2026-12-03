//! Inspector subagents section: delegated tasks and local child threads with
//! live status, attention indicators, inline stop actions, and hover previews.

use std::{collections::HashSet, time::Duration};

use rune::{El, Tx, col, row, text};
use rune_kit::{IconButtonVariant, Placement};
use viz_client::{
    present::task_preview,
    protocol::{Attention, TaskId, ThreadId, ThreadSummary},
};

use super::collapsible_section;
use crate::{
    app::Desktop,
    state::{
        AgentStanding, TimelineItem, agent_standing, child_link, delegated_task, local_child,
        spawned_subagent, subagent_title, thread_title,
    },
    theme::{S4, S8, S12, Size, Theme},
    ui,
};

/// Fixed width of the fallback hover preview card for remote or non-local
/// subagents (matches sidebar hover cards).
const PREVIEW_WIDTH: f32 = 248.0;

#[expect(
    clippy::too_many_lines,
    reason = "merges tool calls, task records, and local child threads in one ordered section"
)]
pub(super) fn section(s: &Desktop, id: ThreadId, t: &Theme, layer: &mut Vec<El>) -> Option<El> {
    let m = &s.model;
    let transcript = m.transcript();
    let tools = transcript
        .displayed_history()
        .iter()
        .chain(&transcript.acp_partial)
        .rev()
        .filter_map(|item| match item {
            TimelineItem::Tool(tool) if spawned_subagent(tool) => Some(tool),
            _ => None,
        });
    let is_local = |environment: Option<&str>| {
        environment.is_none_or(|env| Some(env) == m.connection.environment.as_deref())
    };
    let mut tasks = HashSet::new();
    let mut local_threads = HashSet::new();
    let mut rows = Vec::new();
    let mut active_count = 0usize;

    for tool in tools {
        let task = delegated_task(m, tool);
        if task.is_some_and(|task| !tasks.insert(task.id)) {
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
        let standing = agent_standing(m, tool, task);
        if standing.active() {
            active_count += 1;
        }
        let target = child_link(tool, task)
            .filter(|_| task.is_none_or(|task| task.reachable))
            .map(|(thread, env)| (thread, env.map(str::to_owned)));
        let cancel_task = task.filter(|_| standing.active()).map(|task| task.id);
        let item = SubagentRow {
            key: format!("details-{id}-{}", tool.key),
            title,
            standing,
            subtitle: task.and_then(task_preview),
            target,
            child,
            environment: child_link(tool, task).and_then(|(_, env)| env),
            cancel_task,
        }
        .build(s, t, layer);
        rows.push(item);
    }

    for task in m.tasks().iter().filter(|task| task.parent == id) {
        if tasks.contains(&task.id) {
            continue;
        }
        if let Some(thread) = task.thread
            && is_local(Some(&task.environment))
            && !local_threads.insert(thread)
        {
            continue;
        }
        let child = task
            .thread
            .filter(|_| is_local(Some(&task.environment)))
            .and_then(|thread| m.summary(thread));
        let standing = AgentStanding::for_task(task, child);
        if standing.active() {
            active_count += 1;
        }
        let target = task
            .thread
            .filter(|_| task.reachable)
            .map(|thread| (thread, Some(task.environment.clone())));
        let cancel_task = standing.active().then_some(task.id);
        let row = SubagentRow {
            key: format!("details-{id}-task-{}", task.id),
            title: &task.title,
            standing,
            subtitle: task_preview(task),
            target,
            child,
            environment: Some(&task.environment),
            cancel_task,
        }
        .build(s, t, layer);
        rows.push(row);
    }

    for child in m
        .cache()
        .workspace
        .children(id, m.connection.environment.as_deref())
        .filter(|child| !local_threads.contains(&child.id))
    {
        let standing = AgentStanding::for_thread(child);
        active_count += usize::from(standing.active());
        rows.push(
            SubagentRow {
                key: format!("details-{id}-thread-{}", child.id),
                title: thread_title(child),
                standing,
                subtitle: None,
                target: Some((child.id, None)),
                child: Some(child),
                environment: None,
                cancel_task: None,
            }
            .build(s, t, layer),
        );
    }

    if rows.is_empty() {
        return None;
    }

    let badge = if active_count > 0 {
        format!("{active_count} active · {}", rows.len())
    } else {
        rows.len().to_string()
    };
    let trailing = text(badge)
        .font(t.mono_micro)
        .color(if active_count > 0 {
            t.accent_text
        } else {
            t.faint
        })
        .pr(S4);

    Some(collapsible_section(
        s,
        "inspector-subagents",
        "Subagents",
        true,
        Some(trailing),
        rows,
        t,
    ))
}

struct SubagentRow<'a> {
    key: String,
    title: &'a str,
    standing: AgentStanding,
    subtitle: Option<&'a str>,
    target: Option<(ThreadId, Option<String>)>,
    child: Option<&'a ThreadSummary>,
    environment: Option<&'a str>,
    cancel_task: Option<TaskId>,
}

impl SubagentRow<'_> {
    fn status_display(&self, t: &Theme) -> (&'static str, rune::Color, bool) {
        let waiting = self
            .child
            .is_some_and(|child| matches!(child.attention, Some(Attention::Question)));
        if waiting {
            return ("Waiting", t.info, true);
        }
        let ink = match self.standing {
            AgentStanding::Working | AgentStanding::Question => t.accent,
            AgentStanding::Failed => t.danger,
            AgentStanding::Done => t.success,
            AgentStanding::Queued | AgentStanding::Stopped | AgentStanding::Unreachable => t.muted,
        };
        (self.standing.label(true), ink, false)
    }

    fn subtitle_text(&self, s: &Desktop) -> Option<String> {
        let remote_env = self
            .environment
            .filter(|env| Some(*env) != s.model.connection.environment.as_deref());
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
        match (remote_env, branch.or(self.subtitle)) {
            (Some(env), Some(detail)) => Some(format!("{env} · {detail}")),
            (Some(env), None) => Some(env.to_owned()),
            (None, Some(detail)) => Some(detail.to_owned()),
            (None, None) => None,
        }
    }

    fn preview_card(
        &self,
        s: &Desktop,
        status_word: &'static str,
        ink: rune::Color,
        t: &Theme,
    ) -> El {
        self.child.map_or_else(
            || {
                col()
                    .w(PREVIEW_WIDTH)
                    .padding(S12)
                    .gap(S8)
                    .child(
                        text(self.title)
                            .font(t.panel_row)
                            .color(t.text_strong)
                            .wrap()
                            .max_lines(3),
                    )
                    .child(text(status_word).font(t.small).color(ink))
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
            |child| crate::sidebar::thread_preview(s, child, s.model.clock_ms(), t),
        )
    }

    fn build(self, s: &Desktop, t: &Theme, layer: &mut Vec<El>) -> El {
        let (status_word, ink, waiting_question) = self.status_display(t);
        let mark = self
            .child
            .map_or(&ui::BOT, |child| ui::harness_icon(&child.harness));

        // Keyed so the status word keeps its identity as the dot or spinner
        // in front of it comes and goes.
        let mut status = row().gap(S4).center_y();
        if waiting_question {
            status = status.child(ui::dot(t.info).key("question"));
        } else if self.standing == AgentStanding::Working {
            status = status.child(ui::spinner(t).key("working"));
        }
        status = status.child(text(status_word).key("word").font(t.micro).color(ink));

        if let Some(task_id) = self.cancel_task
            && s.model.connected()
        {
            status = status.child(
                rune_kit::IconButton::new(&ui::STOP)
                    .help("Stop subagent")
                    .variant(IconButtonVariant::GhostMuted)
                    .control_size(Size::Micro.kit())
                    .on_press_tx(move |s: &mut Desktop, tx: &mut Tx| {
                        s.timeline_cancel_task(task_id, tx);
                    })
                    .build(&t.k)
                    .key(format!("{}-stop", self.key))
                    .group_opacity(0.50, 1.0),
            );
        }

        let mut row_builder = ui::list_row(&self.key, self.title)
            .leading_icon(mark)
            .trailing(status);
        if let Some(subtitle) = self.subtitle_text(s) {
            row_builder = row_builder.subtitle(subtitle);
        }
        if let Some((thread, environment)) = self.target.clone() {
            row_builder = row_builder.on_press_tx(move |s: &mut Desktop, tx| {
                s.widgets.subagent_hover = None;
                s.timeline_open_thread_link(thread, environment.clone(), tx);
            });
        }
        let hovered = s.widgets.subagent_hover.as_deref() == Some(self.key.as_str());
        let key = self.key.clone();
        let trigger = row_builder
            .build(t)
            .hover_delays(Duration::from_millis(450), Duration::ZERO)
            .on_hover_change(move |s: &mut Desktop, inside, _| {
                if inside {
                    s.widgets.subagent_hover = Some(key.clone());
                } else if s.widgets.subagent_hover.as_deref() == Some(key.as_str()) {
                    s.widgets.subagent_hover = None;
                }
            });
        crate::sidebar::wrap_hover_card(
            format!("{}-preview", self.key),
            trigger,
            Placement::Left,
            hovered,
            || self.preview_card(s, status_word, ink, t),
            t,
            layer,
        )
    }
}
