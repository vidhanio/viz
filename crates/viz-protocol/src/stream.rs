//! Snapshots and deltas shared by every subscription.

use serde::{Deserialize, Serialize};

use crate::{
    ChildThread, Entry, EntryPage, GitObservation, LiveDelta, Project, ThreadState, ThreadSummary,
};

/// Client-assigned subscription identity, unique within a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WatchGeneration(pub u64);

/// One page of the immutable workspace baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryPage {
    pub seq: u64,
    pub state: Vec<crate::WorkspaceChange>,
    pub more: bool,
}

/// Complete baseline for one subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot<T> {
    pub stream: WatchGeneration,
    pub seq: u64,
    pub state: T,
}

/// A change to a particular subscription baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delta<T> {
    pub stream: WatchGeneration,
    pub base: u64,
    pub seq: u64,
    pub change: T,
}

/// Initial view and runtime state of a thread, captured together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSnapshot {
    pub page: EntryPage,
    pub state: ThreadState,
}

/// Presentation severity hint for a live session notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    Info,
    Warning,
    Error,
}

/// Fire-and-forget live information from a harness session, never persisted
/// to transcript history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionNotice {
    pub severity: NoticeSeverity,
    pub title: String,
    pub description: Option<String>,
}

/// Changes to the thread view and runtime. Entries are committed before the
/// live tail is updated, so a consumer can replace a preview with durable text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadChange {
    Upsert(Vec<Entry>),
    Reset,
    State(Box<ThreadState>),
    Live(LiveDelta),
    Notice(SessionNotice),
}

/// Subscribe to the workspace directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchWorkspace {
    pub stream: WatchGeneration,
    /// Continue reading a frozen directory baseline on this connection.
    pub next: bool,
}

/// Workspace collections share a single revision through one subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkspaceSnapshot {
    pub projects: Vec<Project>,
    pub draft_summaries: Vec<crate::DraftSummary>,
    pub threads: Vec<ThreadSummary>,
    pub delegated: Vec<ChildThread>,
}

pub type GitSnapshot = Snapshot<GitObservation>;
