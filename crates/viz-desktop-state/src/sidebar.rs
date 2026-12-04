//! Sidebar state and triage helpers.

use std::collections::HashSet;

use viz_client::protocol::{Lifecycle, ThreadId};

/// Shelf key for the bottom-anchored Settled drawer.
pub const SHELF_SETTLED: &str = "settled";
/// Number of settled threads revealed per page in the Settled drawer.
pub const SETTLED_PAGE_SIZE: usize = 15;

/// Active project filter restricting visible triage shelves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProjectFilter {
    /// Show threads from every project and projectless threads.
    #[default]
    All,
    /// Show only threads belonging to this project path.
    Project(String),
    /// Show only projectless (scratch) threads.
    NoProject,
}

impl ProjectFilter {
    /// Whether `project` passes this filter given `known_projects`.
    #[must_use]
    pub fn accepts(&self, project: Option<&str>, known_projects: &HashSet<&str>) -> bool {
        let resolved = project.filter(|path| known_projects.contains(path));
        match self {
            Self::All => true,
            Self::Project(path) => resolved == Some(path.as_str()),
            Self::NoProject => resolved.is_none(),
        }
    }
}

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
