//! Pure derivations for child threads and the `viz agent` calls that drive
//! them.

use viz_client::protocol::{ChildThread, ThreadId, ThreadSummary};
pub use viz_transcript::present::{AgentStanding, SubagentCall, SubagentUse};

use super::{Model, ToolRow};

/// Classifies a tool call that ran `viz agent`.
#[must_use]
pub fn subagent_call(tool: &ToolRow) -> Option<SubagentCall> {
    SubagentUse::of(&tool.record).map(|use_| use_.call)
}

/// An acknowledged child and the environment that owns it.
#[must_use]
pub fn child_link(task: &ChildThread) -> Option<(ThreadId, &str)> {
    task.open_thread()
        .map(|child| (child, task.environment.as_str()))
}

/// The cached summary when the child runs here.
#[must_use]
pub fn local_child<'a>(model: &'a Model, task: &ChildThread) -> Option<&'a ThreadSummary> {
    let (child, environment) = child_link(task)?;
    (model.connection.environment.as_deref() == Some(environment))
        .then(|| model.summary(child))
        .flatten()
}

/// The selected thread's child named by a `viz agent` call.
#[must_use]
pub fn delegated_child<'a>(model: &'a Model, tool: &ToolRow) -> Option<&'a ChildThread> {
    let id = SubagentUse::of(&tool.record)?.thread?;
    model
        .delegated()
        .iter()
        .find(|task| task.id == id && Some(task.parent) == model.selection.selected())
}

/// Prefers the owner's thread title over the delegated title or call summary.
#[must_use]
pub fn subagent_title<'a>(
    tool: &'a ToolRow,
    task: Option<&'a ChildThread>,
    child: Option<&'a ThreadSummary>,
) -> &'a str {
    child
        .map(|summary| summary.title.as_str())
        .filter(|title| !title.is_empty())
        .or_else(|| task.map(|task| task.title.as_str()))
        .unwrap_or(&tool.summary)
}
