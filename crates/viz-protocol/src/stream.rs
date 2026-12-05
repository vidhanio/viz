//! Snapshots and deltas shared by every subscription.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    ChildThread, Draft, Entry, EntryPage, GitStatus, LiveDelta, Project, ThreadState, ThreadSummary,
};

/// Client-assigned subscription identity, unique within a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct StreamId(pub u64);

/// A durable sequence qualified by the server epoch that issued it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JournalCursor {
    pub epoch: crate::JournalEpoch,
    pub seq: u64,
}

/// A bounded response. Only the final page activates the live watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchPage<B, C> {
    Baseline {
        cursor: JournalCursor,
        state: B,
        more: bool,
    },
    Replay {
        cursor: JournalCursor,
        changes: Vec<C>,
        more: bool,
    },
    Reset,
}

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
    /// The page contains upserts for the previously loaded window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
}

/// Changes to the thread view and runtime. Entries are committed before the
/// live tail is updated, so a consumer can replace a preview with durable text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ThreadChange {
    Upsert(Vec<Entry>),
    Reset,
    State(Box<ThreadState>),
    Live(LiveDelta),
    /// The subscription's cursor advanced without an in-scope change.
    ///
    /// Sent with a journal watermark so an idle watch remains resumable after
    /// its own records have been pruned, without resending unrelated changes.
    Cursor,
}

/// Subscribe to the workspace directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WatchWorkspace {
    pub stream: StreamId,
    pub since: Option<JournalCursor>,
    /// Continue reading a frozen directory baseline on this connection.
    #[serde(default)]
    pub next: bool,
}

/// Workspace collections share a single revision through one subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
pub struct WorkspaceSnapshot {
    pub projects: Vec<Project>,
    pub drafts: Vec<Draft>,
    pub draft_summaries: Vec<crate::DraftSummary>,
    pub threads: Vec<ThreadSummary>,
    pub delegated: Vec<ChildThread>,
}

pub type GitSnapshot = Snapshot<Option<GitStatus>>;
