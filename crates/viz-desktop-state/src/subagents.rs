//! Pure derivations for delegated tasks and the `viz agent` calls that drive
//! them.

use viz_client::protocol::{Task, ThreadId, ThreadSummary};
pub use viz_transcript::present::{AgentStanding, SubagentCall, SubagentUse};

use super::{Model, ToolRow};

/// Classifies a tool call that ran `viz agent`.
#[must_use]
pub fn subagent_call(tool: &ToolRow) -> Option<SubagentCall> {
    SubagentUse::of(&tool.record).map(|use_| use_.call)
}

/// The child thread of a task and the environment it runs in.
#[must_use]
pub fn child_link(task: &Task) -> Option<(ThreadId, &str)> {
    task.thread.map(|child| (child, task.environment.as_str()))
}

/// The cached summary of a task's child thread, when it runs here.
#[must_use]
pub fn local_child<'a>(model: &'a Model, task: &Task) -> Option<&'a ThreadSummary> {
    let (child, environment) = child_link(task)?;
    (model.connection.environment.as_deref() == Some(environment))
        .then(|| model.summary(child))
        .flatten()
}

/// The selected thread's task that a `viz agent` call names.
#[must_use]
pub fn delegated_task<'a>(model: &'a Model, tool: &ToolRow) -> Option<&'a Task> {
    let id = SubagentUse::of(&tool.record)?.task?;
    model
        .tasks()
        .iter()
        .find(|task| task.id == id && Some(task.parent) == model.selection.selected())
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
