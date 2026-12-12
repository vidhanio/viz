//! Sidebar state and triage helpers.

use viz_client::protocol::{Lifecycle, ThreadId};

/// Shelf key for the bottom-anchored Settled drawer.
pub const SHELF_SETTLED: &str = "settled";
/// Number of settled threads revealed per page in the Settled drawer.
pub const SETTLED_PAGE_SIZE: usize = 15;

pub use viz_client::triage::ProjectFilter;

/// Submenu expanded inside a thread card's context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSubmenu {
    /// Reassign project submenu.
    MoveToProject,
    /// Copy thread ID / branch / worktree path submenu.
    Copy,
}

/// Active inline thread title editor state inside Row 2 of a card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineRename {
    /// Thread being renamed.
    pub thread: ThreadId,
    /// Current draft title string.
    pub value: String,
}

/// Undo payload attached to a 5-second triage undo toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoTriage {
    /// Thread whose lifecycle can be restored.
    pub thread: ThreadId,
    /// Lifecycle snapshot before the triage mutation.
    pub prior: Lifecycle,
}
