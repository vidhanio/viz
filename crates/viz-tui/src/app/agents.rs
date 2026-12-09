use ratatui::text::{Line, Span};
use viz_client::protocol::{CancelChild, CancelWork, ThreadId, WorkItem};
pub use viz_transcript::present::AgentStanding as Standing;
use viz_transcript::present::{delegation_preview, live_work};

use super::{App, Choice};
use crate::{
    picker::{Item, Picker, truncate},
    theme,
};

#[derive(Debug, Clone)]
pub struct Agent {
    pub title: String,
    pub standing: Standing,
    pub thread: Option<ThreadId>,
    pub id: ThreadId,
    pub delegated: bool,
    pub environment: Option<String>,
    pub outcome: Option<String>,
}

pub fn agents(app: &App) -> Vec<Agent> {
    let (Some(id), Some(workspace)) = (app.thread, &app.workspace) else {
        return Vec::new();
    };
    workspace
        .subagents(id, Some(&app.ctx.environment))
        .into_iter()
        .map(|child| Agent {
            title: child.title.to_owned(),
            standing: Standing::for_subagent(child.delivery, child.summary),
            thread: (child.can_open && child.environment.is_none()).then_some(child.id),
            id: child.id,
            delegated: child.delivery.is_some(),
            environment: child.environment.map(str::to_owned),
            outcome: child
                .delivery
                .and_then(delegation_preview)
                .map(str::to_owned),
        })
        .collect()
}

pub fn active_agents(app: &App) -> usize {
    agents(app)
        .iter()
        .filter(|agent| agent.standing.active())
        .count()
}

pub(super) fn open_agents(app: &mut App) {
    let agents = agents(app);
    if agents.is_empty() {
        app.flash("This thread has no subagents");
        return;
    }
    let items = agents
        .into_iter()
        .map(|agent| {
            let detail = [
                Some(agent.standing.label(false).to_owned()),
                agent
                    .environment
                    .as_ref()
                    .map(|environment| format!("on {environment}")),
                agent
                    .outcome
                    .as_deref()
                    .map(|outcome| truncate(outcome, 80)),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            let value = agent
                .thread
                .map_or(Choice::ChildThread(agent.id), Choice::Thread);
            Item {
                label: agent.title,
                detail,
                current: false,
                value,
            }
        })
        .collect();
    app.pick = Some(Picker::new("Subagents", items));
}

/// Lists what can be cancelled without stopping the turn: delegated
/// subagents, and the terminals and tool calls the harness allows.
pub(super) fn open_cancel(app: &mut App) {
    let mut items: Vec<Item<Choice>> = agents(app)
        .into_iter()
        .filter(|agent| agent.standing.active() && agent.delegated)
        .map(|agent| Item {
            detail: agent.standing.label(false).to_owned(),
            label: agent.title,
            current: false,
            value: Choice::CancelChild(agent.id),
        })
        .collect();
    if let Some(state) = &app.state {
        items.extend(
            live_work(state)
                .into_iter()
                .filter(|work| work.cancellable)
                .map(|work| Item {
                    detail: match work.item {
                        WorkItem::Terminal { .. } => "terminal",
                        WorkItem::ToolCall { .. } => "tool call",
                        WorkItem::Subagent { .. } => "subagent",
                    }
                    .to_owned(),
                    label: work.label,
                    current: false,
                    value: Choice::CancelWork(work.item.clone()),
                }),
        );
    }
    if items.is_empty() {
        app.flash("Nothing running can be cancelled on its own");
        return;
    }
    app.pick = Some(Picker::new("Cancel", items));
}

/// Cancels one terminal or tool call of the open thread, leaving its turn
/// running.
pub(super) fn cancel_work(app: &mut App, item: WorkItem) {
    let Some(thread) = app.thread else {
        return;
    };
    app.done_request("cancel the work", CancelWork { thread, item });
    app.flash("Cancelling…");
}

pub(super) fn cancel_subagent(app: &mut App, task: ThreadId) {
    app.done_request(
        "cancel the subagent",
        CancelChild {
            thread: task,
            parent: None,
        },
    );
    app.flash("Cancelling the subagent…");
}

pub(super) fn describe_subagent(app: &mut App, task: ThreadId) {
    let Some(task) = app
        .workspace
        .as_ref()
        .and_then(|workspace| {
            workspace
                .delegated()
                .iter()
                .find(|candidate| candidate.id == task)
        })
        .cloned()
    else {
        return;
    };
    let standing = Standing::for_child(&task, None);
    let meta = if task.environment == app.ctx.environment {
        format!("  {}", standing.label(false))
    } else {
        format!("  {} · on {}", standing.label(false), task.environment)
    };
    let mut lines = vec![Line::from(vec![
        Span::styled("◆ ", theme::accent()),
        Span::styled(task.title.clone(), theme::bold()),
        Span::styled(meta, theme::dim()),
    ])];
    let body = task.error.as_deref().or(task.result.as_deref());
    lines.extend(body.into_iter().flat_map(str::lines).map(|line| {
        Line::styled(
            format!("  {line}"),
            if task.error.is_some() {
                theme::error()
            } else {
                theme::dim()
            },
        )
    }));
    app.say_lines(lines);
}

pub(super) fn open_parent(app: &mut App) {
    match app
        .summary()
        .map(|summary| (summary.parent, summary.parent_environment.clone()))
    {
        Some((Some(parent), environment))
            if environment
                .as_deref()
                .is_none_or(|environment| environment == app.ctx.environment) =>
        {
            app.switch_to(parent, None);
        }
        Some((Some(_), Some(environment))) => {
            app.flash(format!("The parent thread runs on {environment}"));
        }
        _ => app.flash("This thread is not a subagent"),
    }
}
