//! Indexed replica of a server environment's workspace with optional
//! optimistic thread edits.
//!
//! The replica folds full snapshots and incremental changes. Only thread
//! summaries carry optimistic overrides: an edit stays visible until both its
//! own acknowledgment and the workspace revision that includes it arrive.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
};

use viz_protocol::{
    ChildThread, DraftId, Project, ThreadId, ThreadSummary, WorkspaceChange, WorkspaceSnapshot,
};

use crate::{
    Ticket,
    triage::{ThreadQuery, ThreadTriage as _},
};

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

/// One row per child, joined with the local owner's summary when available.
#[derive(Debug, Clone, Copy)]
pub struct Subagent<'a> {
    pub id: ThreadId,
    pub title: &'a str,
    pub summary: Option<&'a ThreadSummary>,
    pub delivery: Option<&'a ChildThread>,
    /// The peer that owns this child, when it is not local.
    pub environment: Option<&'a str>,
    /// Whether the child has started and its owning server can be reached.
    pub can_open: bool,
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

    /// The thread `thread` nests under: its parent, when that parent is in
    /// this replica, belongs to this environment, and is not archived.
    ///
    /// This is the one visibility policy for delegated children: lists
    /// (the desktop sidebar, the palette's recent threads, TUI `/resume`,
    /// and project counts) show a nested child under its parent rather than
    /// on its own, and a child whose parent is gone, archived, or elsewhere
    /// stands on its own. Text search still finds every thread.
    #[must_use]
    pub fn nesting_parent(
        &self,
        thread: &ThreadSummary,
        environment: Option<&str>,
    ) -> Option<&ThreadSummary> {
        Self::local_parent(thread, environment)
            .and_then(|parent| self.summary(parent))
            .filter(|parent| !parent.lifecycle.archived)
    }

    pub(crate) fn local_parent(
        thread: &ThreadSummary,
        environment: Option<&str>,
    ) -> Option<ThreadId> {
        thread.parent.filter(|_| {
            thread
                .parent_environment
                .as_deref()
                .is_none_or(|origin| Some(origin) == environment)
        })
    }

    /// The threads `query` lists, in its order. `environment` is the one this
    /// replica serves, which decides whether a parent is nested under.
    #[must_use]
    pub fn list_threads(
        &self,
        environment: Option<&str>,
        query: ThreadQuery<'_>,
    ) -> Vec<&ThreadSummary> {
        let mut threads: Vec<&ThreadSummary> = self
            .threads()
            .filter(|thread| {
                query.accepts(thread, self)
                    && (query.stands_alone(thread)
                        || !self
                            .nesting_parent(thread, environment)
                            .is_some_and(|parent| query.accepts(parent, self)))
            })
            .collect();
        match query {
            ThreadQuery::Triage { .. } => threads.sort_by_key(|thread| thread.triage_order()),
            ThreadQuery::Resume { here, .. } => {
                let mut latest: HashMap<Option<&str>, i64> = HashMap::new();
                for thread in &threads {
                    let time = latest
                        .entry(thread.project.as_deref())
                        .or_insert(thread.updated_at);
                    *time = (*time).max(thread.updated_at);
                }
                threads.sort_by_key(|thread| {
                    let project = thread.project.as_deref();
                    (
                        Reverse(here.is_some() && project == here),
                        Reverse(latest.get(&project).copied().unwrap_or_default()),
                        project,
                        Reverse(thread.updated_at),
                    )
                });
            }
        }
        threads
    }

    /// Whether `thread` stands on its own in lists; see
    /// [`Self::nesting_parent`].
    #[must_use]
    pub fn is_top_level(&self, thread: &ThreadSummary, environment: Option<&str>) -> bool {
        self.nesting_parent(thread, environment).is_none()
    }

    /// Visible child threads whose parent belongs to this environment.
    pub fn children<'a>(
        &'a self,
        parent: ThreadId,
        environment: Option<&'a str>,
    ) -> impl Iterator<Item = &'a ThreadSummary> {
        self.threads().filter(move |child| {
            child.parent == Some(parent)
                && child
                    .parent_environment
                    .as_deref()
                    .is_none_or(|origin| Some(origin) == environment)
                && !child.lifecycle.archived
        })
    }

    /// Combines the origin's delivery records with ordinary local children.
    /// A pending or unreachable delivery remains visible without an open
    /// target.
    #[must_use]
    pub fn subagents<'a>(
        &'a self,
        parent: ThreadId,
        environment: Option<&'a str>,
    ) -> Vec<Subagent<'a>> {
        let mut seen = HashSet::new();
        let mut rows: Vec<_> = self
            .delegated
            .iter()
            .filter(|child| child.parent == parent && seen.insert(child.id))
            .map(|child| {
                let peer = (Some(child.environment.as_str()) != environment)
                    .then_some(child.environment.as_str());
                let summary = child
                    .open_thread()
                    .filter(|_| peer.is_none())
                    .and_then(|id| self.summary(id));
                let title = summary
                    .map(|summary| summary.title.as_str())
                    .filter(|title| !title.is_empty())
                    .unwrap_or(child.title.as_str());
                Subagent {
                    id: child.id,
                    title,
                    summary,
                    delivery: Some(child),
                    environment: peer,
                    can_open: child.started && child.reachable,
                }
            })
            .collect();
        rows.extend(
            self.children(parent, environment)
                .filter(|child| seen.insert(child.id))
                .map(|child| Subagent {
                    id: child.id,
                    title: if child.title.is_empty() {
                        "New thread"
                    } else {
                        &child.title
                    },
                    summary: Some(child),
                    delivery: None,
                    environment: None,
                    can_open: true,
                }),
        );
        rows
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

    /// Every saved draft, without prompts.
    pub fn draft_summaries(&self) -> impl Iterator<Item = &viz_protocol::DraftSummary> {
        self.draft_summaries.values()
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

#[cfg(test)]
pub(crate) mod tests {
    use viz_protocol::{Lifecycle, ProjectId, ThreadStatus};

    use super::*;

    fn project(path: &str, name: &str) -> Project {
        Project {
            id: ProjectId::new(),
            path: path.into(),
            name: name.into(),
            head: viz_protocol::CheckoutHead::Git { branch: None },
        }
    }

    pub fn thread(id: u128, title: &str) -> ThreadSummary {
        ThreadSummary {
            id: ThreadId::from_u128(id),
            title: title.into(),
            harness: "claude".into(),
            harness_name: "Claude".into(),
            model: None,
            thinking: None,
            project: None,
            worktree: None,
            parent: None,
            parent_environment: None,
            status: ThreadStatus::Idle,
            awaiting_question: false,
            waiting_on: 0,
            lifecycle: Lifecycle::default(),
            last_input_at: None,
            updated_at: 0,
        }
    }

    #[test]
    fn applies_snapshot_and_incremental_changes() {
        let mut replica = WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                draft_summaries: Vec::new(),
                projects: vec![project("/b", "Beta")],
                threads: vec![thread(1, "First")],
                delegated: Vec::new(),
            },
        );
        replica.apply_change(WorkspaceChange::ProjectUpsert {
            project: Box::new(project("/a", "Alpha")),
        });
        let names: Vec<&str> = replica
            .projects()
            .map(|project| project.name.as_str())
            .collect();
        assert_eq!(names, ["Alpha", "Beta"]);

        replica.apply_change(WorkspaceChange::ThreadUpsert {
            thread: Box::new(thread(2, "Second")),
        });
        let titles: Vec<&str> = replica
            .threads()
            .map(|thread| thread.title.as_str())
            .collect();
        assert_eq!(titles, ["Second", "First"]);

        replica.apply_change(WorkspaceChange::ThreadRemoved {
            thread: ThreadId::from_u128(1),
        });
        assert_eq!(replica.thread_count(), 1);
        assert!(replica.summary(ThreadId::from_u128(1)).is_none());
    }

    #[test]
    fn subagent_view_joins_a_local_delivery_and_keeps_unreachable_peers_visible() {
        let parent = ThreadId::from_u128(1);
        let local = ThreadId::from_u128(2);
        let peer = ThreadId::from_u128(3);
        let record = |id, environment: &str, reachable| ChildThread {
            id,
            parent,
            environment: environment.to_owned(),
            started: true,
            run: None,
            status: viz_protocol::RunStatus::Completed,
            reachable,
            title: "Launch title".into(),
            result: Some("answer".into()),
            error: None,
        };
        let replica = WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                draft_summaries: Vec::new(),
                projects: Vec::new(),
                threads: vec![
                    thread(1, "Parent"),
                    ThreadSummary {
                        parent: Some(parent),
                        ..thread(2, "Renamed child")
                    },
                ],
                delegated: vec![record(local, "local", true), record(peer, "peer", false)],
            },
        );

        let rows = replica.subagents(parent, Some("local"));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "Renamed child");
        assert!(rows[0].summary.is_some() && rows[0].can_open);
        assert_eq!(rows[1].environment, Some("peer"));
        assert!(!rows[1].can_open);
        assert_eq!(
            rows[1]
                .delivery
                .and_then(|delivery| delivery.result.as_deref()),
            Some("answer")
        );
    }

    #[test]
    fn children_nest_only_under_a_present_unarchived_local_parent() {
        let child = |id, parent: u128| ThreadSummary {
            parent: Some(ThreadId::from_u128(parent)),
            ..thread(id, "child")
        };
        let mut archived = thread(2, "archived parent");
        archived.lifecycle.archived = true;
        let remote = ThreadSummary {
            parent_environment: Some("remote".into()),
            ..child(13, 1)
        };
        let replica = WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                draft_summaries: Vec::new(),
                projects: Vec::new(),
                threads: vec![
                    thread(1, "parent"),
                    archived,
                    child(10, 1),
                    child(11, 2),
                    child(12, 99),
                    remote,
                ],
                delegated: Vec::new(),
            },
        );
        let top: Vec<ThreadId> = replica
            .threads()
            .filter(|thread| replica.is_top_level(thread, Some("local")))
            .map(|thread| thread.id)
            .collect();
        let expected: Vec<ThreadId> = [1, 2, 11, 12, 13]
            .into_iter()
            .map(ThreadId::from_u128)
            .collect();
        assert_eq!(top, expected);
    }
}
