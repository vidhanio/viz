//! Pure derivations for delegated tasks and subagent tool calls.

pub use viz_client::present::AgentStanding;
use viz_client::protocol::{Task, ThreadId, ThreadSummary};

use super::{Model, ToolBadge, ToolRow};

/// How a viz tool call relates to a delegated subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentCall {
    /// Spawned a new delegated task or thread.
    Spawn,
    /// Sent input to an existing thread.
    Message,
    /// Checked status or read transcript.
    Read,
    /// Listed tasks.
    List,
    /// Cancelled a task or stopped a thread.
    Cancel,
}

/// Uses the task or local child when available, falling back to the tool row.
#[must_use]
pub fn agent_standing(model: &Model, tool: &ToolRow, task: Option<&Task>) -> AgentStanding {
    let child = local_child(model, tool, task);
    if let Some(task) = task {
        return AgentStanding::for_task(task, child);
    }
    if let Some(child) = child {
        return AgentStanding::for_thread(child);
    }
    match tool.status {
        ToolBadge::Running => AgentStanding::Working,
        ToolBadge::Failed => AgentStanding::Failed,
        ToolBadge::Abandoned => AgentStanding::Stopped,
        ToolBadge::Done if tool.record.viz.as_ref().and_then(|viz| viz.child).is_some() => {
            AgentStanding::Done
        }
        ToolBadge::Pending | ToolBadge::Done => AgentStanding::Queued,
    }
}

/// Classifies a tool call if it targets a viz subagent / delegation tool.
#[must_use]
pub fn subagent_call(tool: &ToolRow) -> Option<SubagentCall> {
    let name = tool
        .record
        .viz
        .as_ref()
        .map_or(tool.name.as_str(), |viz| viz.tool.as_str());
    match name {
        "delegate_task" => Some(SubagentCall::Spawn),
        "thread_launch" if tool.record.viz.as_ref().and_then(|viz| viz.child).is_some() => {
            Some(SubagentCall::Spawn)
        }
        "thread_send" => Some(SubagentCall::Message),
        "task_status" | "thread_read" => Some(SubagentCall::Read),
        "task_list" => Some(SubagentCall::List),
        "task_cancel" | "thread_stop" => Some(SubagentCall::Cancel),
        _ => None,
    }
}

/// Whether `tool` spawned a subagent and did not fail before creation.
#[must_use]
pub fn spawned_subagent(tool: &ToolRow) -> bool {
    subagent_call(tool) == Some(SubagentCall::Spawn) && tool.status != ToolBadge::Failed
}

/// Resolves the target thread and optional remote environment of a delegation.
#[must_use]
pub fn child_link<'a>(
    tool: &'a ToolRow,
    task: Option<&'a Task>,
) -> Option<(ThreadId, Option<&'a str>)> {
    task.and_then(|task| {
        task.thread
            .map(|child| (child, Some(task.environment.as_str())))
    })
    .or_else(|| {
        tool.record
            .viz
            .as_ref()
            .and_then(|viz| viz.child)
            .map(|child| {
                (
                    child,
                    tool.record
                        .viz
                        .as_ref()
                        .and_then(|viz| viz.environment.as_deref()),
                )
            })
    })
}

/// Finds the cached local child thread summary for a delegation, if local.
#[must_use]
pub fn local_child<'a>(
    model: &'a Model,
    tool: &ToolRow,
    task: Option<&Task>,
) -> Option<&'a ThreadSummary> {
    let (child, environment) = child_link(tool, task)?;
    environment
        .is_none_or(|environment| model.connection.environment.as_deref() == Some(environment))
        .then(|| model.summary(child))
        .flatten()
}

/// Matches a tool call to its durable task record under the selected thread.
#[must_use]
pub fn delegated_task<'a>(model: &'a Model, tool: &ToolRow) -> Option<&'a Task> {
    if let Some(id) = &tool.record.task_id {
        return model
            .tasks()
            .iter()
            .find(|task| task.id == *id && Some(task.parent) == model.selection.selected());
    }
    let child = tool.record.viz.as_ref().and_then(|viz| viz.child)?;
    let environment = tool
        .record
        .viz
        .as_ref()
        .and_then(|viz| viz.environment.as_deref())
        .or(model.connection.environment.as_deref());
    model.tasks().iter().find(|task| {
        Some(task.parent) == model.selection.selected()
            && task.thread == Some(child)
            && Some(task.environment.as_str()) == environment
    })
}

/// Prefers the child thread's title over the task title or call summary.
#[must_use]
pub fn subagent_title<'a>(
    tool: &'a ToolRow,
    task: Option<&'a Task>,
    child: Option<&'a ThreadSummary>,
) -> &'a str {
    child
        .map(|summary| summary.title.as_str())
        .filter(|title| !title.is_empty())
        .or_else(|| task.map(|task| task.title.as_str()))
        .unwrap_or(&tool.summary)
}
