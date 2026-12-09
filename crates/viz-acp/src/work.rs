//! The session's live work the harness reports outside the transcript: what
//! runs in the background and what the user may cancel piece by piece.

use agent_client_protocol::schema::MaybeUndefined;
use viz_protocol::WorkItem;

use crate::schema::{BackgroundWork, StateUpdate, TerminalUpdate, ToolCallStatus, ToolCallUpdate};

/// The latest background and cancellable work the harness reported.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Work {
    /// Background work from the latest state update, in the harness's order.
    pub background: Vec<WorkItem>,
    /// Terminals and tool calls currently advertising `capabilities.cancel`.
    pub cancellable: Vec<WorkItem>,
}

impl Work {
    /// Applies a state update's background snapshot. An update that does not
    /// report background work leaves none known. Returns whether it changed.
    pub fn state(&mut self, update: &StateUpdate) -> bool {
        let background: Vec<WorkItem> = update
            .background()
            .unwrap_or_default()
            .iter()
            .filter_map(background_item)
            .collect();
        replace(&mut self.background, background)
    }

    /// Applies a terminal's capability patch; an exited terminal can no
    /// longer be cancelled. Returns whether anything changed.
    pub fn terminal(&mut self, update: &TerminalUpdate) -> bool {
        let item = WorkItem::Terminal {
            id: update.terminal_id.0.to_string(),
        };
        let exited = matches!(update.exit_status, MaybeUndefined::Value(_));
        let cancellable = match (exited, &update.capabilities) {
            (true, _) | (false, MaybeUndefined::Null) => Some(false),
            (false, MaybeUndefined::Value(capabilities)) => Some(capabilities.cancel.is_some()),
            (false, MaybeUndefined::Undefined) => None,
        };
        cancellable.is_some_and(|cancellable| self.set_cancellable(item, cancellable))
    }

    /// Applies a tool call's capability patch; a settled call can no longer
    /// be cancelled. Returns whether anything changed.
    pub fn tool(&mut self, update: &ToolCallUpdate) -> bool {
        let item = WorkItem::ToolCall {
            id: update.tool_call_id.0.to_string(),
        };
        let settled = matches!(
            update.status,
            MaybeUndefined::Value(ToolCallStatus::Completed | ToolCallStatus::Failed)
        );
        let cancellable = match (settled, &update.capabilities) {
            (true, _) | (false, MaybeUndefined::Null) => Some(false),
            (false, MaybeUndefined::Value(capabilities)) => Some(capabilities.cancel.is_some()),
            (false, MaybeUndefined::Undefined) => None,
        };
        cancellable.is_some_and(|cancellable| self.set_cancellable(item, cancellable))
    }

    fn set_cancellable(&mut self, item: WorkItem, cancellable: bool) -> bool {
        let position = self.cancellable.iter().position(|known| *known == item);
        match (position, cancellable) {
            (None, true) => {
                self.cancellable.push(item);
                true
            }
            (Some(index), false) => {
                self.cancellable.remove(index);
                true
            }
            (None, false) | (Some(_), true) => false,
        }
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP background work is non-exhaustive; unknown kinds name nothing viz can show"
)]
fn background_item(work: &BackgroundWork) -> Option<WorkItem> {
    match work {
        BackgroundWork::Terminal(terminal) => Some(WorkItem::Terminal {
            id: terminal.terminal_id.0.to_string(),
        }),
        BackgroundWork::ToolCall(call) => Some(WorkItem::ToolCall {
            id: call.tool_call_id.0.to_string(),
        }),
        BackgroundWork::Subagent(subagent) => Some(WorkItem::Subagent {
            session_id: subagent.session_id.0.to_string(),
        }),
        _ => None,
    }
}

fn replace(current: &mut Vec<WorkItem>, next: Vec<WorkItem>) -> bool {
    if *current == next {
        return false;
    }
    *current = next;
    true
}
