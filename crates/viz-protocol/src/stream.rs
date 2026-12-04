//! Snapshots and deltas shared by every subscription.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    ChildThread, Draft, Entry, EntryPage, GitStatus, LiveDelta, Project, ThreadState,
    ThreadSummary, WorkspaceChange,
};

/// Client-assigned subscription identity, unique within a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct StreamId(pub u64);

/// Complete baseline for one subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Snapshot<T> {
    pub stream: StreamId,
    pub seq: u64,
    pub state: T,
}

/// A change to a particular subscription baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Delta<T> {
    pub stream: StreamId,
    pub base: u64,
    pub seq: u64,
    pub change: T,
}

/// Initial view and runtime state of a thread, captured together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ThreadSnapshot {
    pub page: EntryPage,
    pub state: ThreadState,
}

/// Changes to the thread view and runtime. Entries are committed before the
/// live tail is updated, so a consumer can replace a preview with durable text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ThreadChange {
    Append(Vec<Entry>),
    State(Box<ThreadState>),
    Live(LiveDelta),
}

/// Subscribe to the workspace directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WatchWorkspace {
    pub stream: StreamId,
}

/// Workspace collections share a single revision through one subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceSnapshot {
    pub projects: Vec<Project>,
    pub drafts: Vec<Draft>,
    pub threads: Vec<ThreadSummary>,
    pub delegated: Vec<ChildThread>,
}

impl WorkspaceSnapshot {
    /// Applies entity changes without changing the subscription revision.
    /// A resync marker is handled by the stream owner.
    pub fn apply(&mut self, change: WorkspaceChange) {
        fn put<T>(items: &mut Vec<T>, matches: impl Fn(&T) -> bool, value: Option<T>) {
            match (items.iter().position(matches), value) {
                (Some(index), Some(value)) => items[index] = value,
                (Some(index), None) => {
                    items.remove(index);
                }
                (None, Some(value)) => items.push(value),
                (None, None) => {}
            }
        }
        match change {
            WorkspaceChange::ProjectUpsert { project } => {
                let path = project.path.clone();
                put(&mut self.projects, |item| item.path == path, Some(*project));
            }
            WorkspaceChange::ProjectRemoved { project } => {
                put(&mut self.projects, |item| item.path == project, None);
            }
            WorkspaceChange::DraftUpsert { draft } => {
                let id = draft.id;
                put(&mut self.drafts, |item| item.id == id, Some(*draft));
            }
            WorkspaceChange::DraftRemoved { draft } => {
                put(&mut self.drafts, |item| item.id == draft, None);
            }
            WorkspaceChange::ThreadUpsert { thread } => {
                let id = thread.id;
                put(&mut self.threads, |item| item.id == id, Some(*thread));
            }
            WorkspaceChange::ThreadRemoved { thread } => {
                put(&mut self.threads, |item| item.id == thread, None);
            }
            WorkspaceChange::ChildUpsert { child: task } => {
                let id = task.id;
                put(&mut self.delegated, |item| item.id == id, Some(*task));
            }
            WorkspaceChange::ChildRemoved { thread: task } => {
                put(&mut self.delegated, |item| item.id == task, None);
            }
            WorkspaceChange::Resync => {}
        }
    }
}

pub type GitSnapshot = Snapshot<Option<GitStatus>>;
