//! Indexed replica of a server environment's workspace with optional
//! optimistic thread edits.
//!
//! The replica folds full snapshots and incremental changes. Only thread
//! summaries carry optimistic overrides: an edit stays visible until both its
//! own acknowledgment and the workspace revision that includes it arrive.

use std::collections::{BTreeMap, HashMap};

use viz_protocol::{
    ChildThread, DraftId, Project, ThreadId, ThreadSummary, WorkspaceChange, WorkspaceSnapshot,
};

use crate::Ticket;

/// Indexed client replica of one environment's `workspace.watch` state.
///
/// Projects and threads keep O(log n) lookup maps alongside display-order
/// vectors, drafts are indexed by [`DraftId`], delegated children keep
/// newest-first order, and optimistic thread edits overlay server values until
/// the server revision catches up.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceReplica {
    /// Latest applied server workspace revision (`0` before first snapshot).
    rev: u64,
    projects: BTreeMap<String, Project>,
    project_order: Vec<String>,
    threads: BTreeMap<ThreadId, ThreadSummary>,
    thread_order: Vec<ThreadId>,
    draft_summaries: BTreeMap<DraftId, viz_protocol::DraftSummary>,
    delegated: Vec<ChildThread>,
    edits: HashMap<ThreadId, Overlay>,
}

/// An optimistic field override. Independent edits compose over incoming rows.
#[derive(Debug, Clone)]
pub enum Edit {
    /// User-provided name.
    Title(String),
    /// Project assignment.
    Project(Option<String>),
    /// Done or reopened.
    Standing(viz_protocol::Standing),
    /// Archive membership.
    Archived(bool),
    /// Attention marker.
    Unread(bool),
}

#[derive(Debug, Clone)]
struct PendingEdit {
    ticket: Ticket,
    field: Edit,
    acknowledged: Option<u64>,
}

#[derive(Debug, Clone)]
struct Overlay {
    value: ThreadSummary,
    pending: Vec<PendingEdit>,
}

impl Overlay {
    fn project(&mut self, server: &ThreadSummary, rev: u64) -> bool {
        self.pending
            .retain(|edit| edit.acknowledged.is_none_or(|ack| rev < ack));
        if self.pending.is_empty() {
            return false;
        }
        self.value.clone_from(server);
        for edit in &self.pending {
            match &edit.field {
                Edit::Title(title) => self.value.title.clone_from(title),
                Edit::Project(project) => self.value.project.clone_from(project),
                Edit::Standing(standing) => self.value.lifecycle.standing = *standing,
                Edit::Archived(archived) => self.value.lifecycle.archived = *archived,
                Edit::Unread(unread) => self.value.lifecycle.unread = *unread,
            }
        }
        true
    }
}

/// A directory owner. The handshake identifies the gateway by name too.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    /// Endpoint before its first handshake.
    #[default]
    Gateway,
    /// Environment identified by the server.
    Named(String),
}

/// An execution destination within the directory.
pub type ThreadTarget = (Owner, ThreadId);

impl Owner {
    /// Server name for navigation, once known.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Gateway => None,
            Self::Named(name) => Some(name),
        }
    }

    /// Switch destination when this owner differs from the current one.
    #[must_use]
    pub fn remote_from(&self, current: &Self) -> Option<&str> {
        self.name().filter(|_| self != current)
    }

    pub(crate) fn replica<'a>(
        &self,
        replicas: &'a BTreeMap<Self, WorkspaceReplica>,
    ) -> &'a WorkspaceReplica {
        static EMPTY: std::sync::LazyLock<WorkspaceReplica> =
            std::sync::LazyLock::new(WorkspaceReplica::default);
        replicas.get(self).unwrap_or(&EMPTY)
    }

    /// Parent within this owner's selection.
    #[must_use]
    pub(crate) fn local_parent(&self, thread: &ThreadSummary) -> Option<ThreadId> {
        thread.parent.filter(|_| {
            thread
                .parent_environment
                .as_deref()
                .is_none_or(|name| Some(name) == self.name())
        })
    }
}

/// One child joined to its execution owner's summary when available.
#[derive(Debug, Clone)]
pub struct Subagent<'a> {
    /// Execution destination.
    pub target: ThreadTarget,
    /// Current title or delivery label.
    pub title: &'a str,
    /// Execution state.
    pub summary: Option<&'a ThreadSummary>,
    /// Origin's delivery record.
    pub delivery: Option<&'a ChildThread>,
    /// Whether navigation can open the child.
    pub can_open: bool,
}

impl Subagent<'_> {
    /// Combined delivery and execution status for directory views.
    #[must_use]
    pub fn standing(&self) -> viz_transcript::present::AgentStanding {
        viz_transcript::present::AgentStanding::for_subagent(self.delivery, self.summary)
    }
}

impl WorkspaceReplica {
    /// The latest applied server workspace revision, `0` before a snapshot.
    #[must_use]
    pub const fn rev(&self) -> u64 {
        self.rev
    }

    /// Builds a replica from a full [`WorkspaceSnapshot`] at revision `rev`.
    #[must_use]
    pub fn from_snapshot(rev: u64, snapshot: WorkspaceSnapshot) -> Self {
        let mut replica = Self {
            rev,
            delegated: snapshot.delegated,
            draft_summaries: snapshot
                .draft_summaries
                .into_iter()
                .map(|draft| (draft.id, draft))
                .collect(),
            ..Self::default()
        };
        replica.project_order.reserve(snapshot.projects.len());
        for project in snapshot.projects {
            let path = project.path.clone();
            if replica.projects.insert(path.clone(), project).is_none() {
                replica.project_order.push(path);
            }
        }
        replica.thread_order.reserve(snapshot.threads.len());
        for thread in snapshot.threads {
            let id = thread.id;
            if replica.threads.insert(id, thread).is_none() {
                replica.thread_order.push(id);
            }
        }
        replica
    }

    /// Advances the applied revision and expires reconciled optimistic edits.
    pub(crate) fn advance_rev(&mut self, rev: u64) {
        self.rev = rev;
        self.edits.retain(|id, overlay| {
            self.threads
                .get(id)
                .is_some_and(|server| overlay.project(server, rev))
        });
    }

    /// Applies one incremental [`WorkspaceChange`] delta.
    pub(crate) fn apply_change(&mut self, change: WorkspaceChange) {
        match change {
            WorkspaceChange::ThreadUpsert { thread } => self.upsert_thread(*thread),
            WorkspaceChange::ThreadRemoved { thread } => {
                // A deletion also invalidates any optimistic edit.
                self.edits.remove(&thread);
                self.threads.remove(&thread);
                self.thread_order.retain(|id| *id != thread);
            }
            WorkspaceChange::ProjectUpsert { project } => self.upsert_project(*project),
            WorkspaceChange::ProjectRemoved { project } => {
                self.projects.remove(&project);
                self.project_order.retain(|path| *path != project);
            }
            WorkspaceChange::DraftRemoved { draft } => {
                self.draft_summaries.remove(&draft);
            }
            WorkspaceChange::ChildUpsert { child: task } => self.upsert_child(*task),
            WorkspaceChange::ChildRemoved { thread: task } => {
                self.delegated.retain(|child| child.id != task);
            }
            WorkspaceChange::DraftSummaryUpsert { draft } => {
                self.draft_summaries.insert(draft.id, *draft);
            }
            WorkspaceChange::Resync => {}
        }
    }

    /// A copy of the authoritative directory for a newly attached view.
    #[must_use]
    pub fn snapshot(&self) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            projects: self.projects().cloned().collect(),
            draft_summaries: self.draft_summaries.values().cloned().collect(),
            threads: self.threads().cloned().collect(),
            delegated: self.delegated.clone(),
        }
    }

    /// Apply an ordered batch and expire local overlays covered by it.
    pub fn apply_batch(&mut self, rev: u64, changes: impl IntoIterator<Item = WorkspaceChange>) {
        for change in changes {
            self.apply_change(change);
        }
        self.advance_rev(rev);
    }

    /// Inserts or replaces a project and keeps display order sorted by
    /// `(name, path)`.
    fn upsert_project(&mut self, project: Project) {
        let path = project.path.clone();
        if self.projects.insert(path.clone(), project).is_none() {
            self.project_order.push(path);
        }
        self.project_order
            .sort_unstable_by(|left_path, right_path| {
                let left = self.projects.get(left_path);
                let right = self.projects.get(right_path);
                match (left, right) {
                    (Some(left), Some(right)) => left
                        .name
                        .cmp(&right.name)
                        .then_with(|| left.path.cmp(&right.path)),
                    _ => left_path.cmp(right_path),
                }
            });
    }

    /// Looks up a project by its absolute path.
    #[must_use]
    pub fn project(&self, path: &str) -> Option<&Project> {
        self.projects.get(path)
    }

    /// Projects in display order.
    pub fn projects(&self) -> impl Iterator<Item = &Project> {
        self.project_order
            .iter()
            .filter_map(|path| self.project(path))
    }

    /// Whether any projects are cached.
    #[must_use]
    pub fn has_projects(&self) -> bool {
        !self.projects.is_empty()
    }

    // ----- Threads -----------------------------------------------------

    /// Inserts or updates a single thread summary in place (newest first on
    /// insert).
    fn upsert_thread(&mut self, thread: ThreadSummary) {
        let id = thread.id;
        if self.threads.insert(id, thread).is_none() {
            self.thread_order.insert(0, id);
        }
    }

    /// Looks up a thread summary by id, preferring a pending optimistic edit.
    #[must_use]
    pub fn summary(&self, id: ThreadId) -> Option<&ThreadSummary> {
        self.edits
            .get(&id)
            .map(|edit| &edit.value)
            .or_else(|| self.threads.get(&id))
    }

    /// Hold a field until both its acknowledgment and directory revision
    /// arrive.
    pub fn hold_thread_edit(&mut self, ticket: Ticket, id: ThreadId, field: Edit) {
        let Some(server) = self.threads.get(&id) else {
            return;
        };
        let overlay = self.edits.entry(id).or_insert_with(|| Overlay {
            value: server.clone(),
            pending: Vec::new(),
        });
        overlay.pending.push(PendingEdit {
            ticket,
            field,
            acknowledged: None,
        });
        overlay.project(server, self.rev);
    }

    /// An accepted write supersedes earlier intentions for the same field.
    pub fn acknowledge_thread_edit(&mut self, ticket: Ticket, rev: u64) {
        for overlay in self.edits.values_mut() {
            let mut accepted = Vec::new();
            for edit in &mut overlay.pending {
                if edit.ticket == ticket {
                    edit.acknowledged = Some(rev);
                    accepted.push(std::mem::discriminant(&edit.field));
                }
            }
            overlay.pending.retain(|edit| {
                edit.ticket >= ticket || !accepted.contains(&std::mem::discriminant(&edit.field))
            });
        }
        self.advance_rev(self.rev);
    }

    /// Revert just the rejected write.
    pub(crate) fn finish_thread_edit(&mut self, ticket: Ticket) {
        for overlay in self.edits.values_mut() {
            overlay.pending.retain(|edit| edit.ticket != ticket);
        }
        self.advance_rev(self.rev);
    }

    /// Drops every optimistic edit after a disconnect.
    pub fn clear_thread_edits(&mut self) {
        self.edits.clear();
    }

    /// Mutable lookup for a stored thread summary by id.
    pub fn summary_mut(&mut self, id: ThreadId) -> Option<&mut ThreadSummary> {
        self.threads.get_mut(&id)
    }

    /// Thread summaries in display order.
    pub fn threads(&self) -> impl Iterator<Item = &ThreadSummary> {
        self.thread_order.iter().filter_map(|id| self.summary(*id))
    }

    /// Number of cached threads.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.threads.len()
    }

    // ----- Drafts ------------------------------------------------------

    /// One saved draft's directory entry.
    #[must_use]
    pub fn draft_summary(&self, id: DraftId) -> Option<&viz_protocol::DraftSummary> {
        self.draft_summaries.get(&id)
    }

    // ----- Tasks -------------------------------------------------------

    /// Inserts or updates one delegated task (newest first on insert).
    fn upsert_child(&mut self, task: ChildThread) {
        if let Some(existing) = self.delegated.iter_mut().find(|item| item.id == task.id) {
            *existing = task;
        } else {
            self.delegated.insert(0, task);
        }
    }

    /// Cached delegated tasks.
    #[must_use]
    pub fn delegated(&self) -> &[ChildThread] {
        &self.delegated
    }
}
