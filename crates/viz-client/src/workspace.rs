//! Pure indexed replica of a server environment's workspace (`projects`,
//! `threads`, `drafts`, and delegated children) with optional optimistic client
//! edits.

use std::collections::{BTreeMap, HashSet};

use viz_protocol::{
    ChildThread, Draft, DraftId, Project, ThreadId, ThreadSummary, WorkspaceChange,
    WorkspaceSnapshot,
};

use crate::core::Overlay;

/// Indexed client replica of one environment's `workspace.watch` state.
///
/// Projects and threads keep O(log n) lookup maps alongside display-order
/// vectors, drafts are indexed by [`DraftId`], delegated children keep
/// newest-first order, and optimistic edits in [`Self::edits`] overlay server
/// values until the server revision catches up.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceReplica {
    /// Latest applied server workspace revision (`0` before first snapshot).
    pub rev: u64,
    projects: BTreeMap<String, Project>,
    project_order: Vec<String>,
    threads: BTreeMap<ThreadId, ThreadSummary>,
    thread_order: Vec<ThreadId>,
    drafts: BTreeMap<DraftId, Draft>,
    draft_summaries: BTreeMap<DraftId, viz_protocol::DraftSummary>,
    delegated: Vec<ChildThread>,
    /// Optimistic client-side edits layered over server state until the server
    /// revision catches up.
    pub edits: Overlay,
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
    /// Builds a replica from a full [`WorkspaceSnapshot`] at revision `rev`.
    #[must_use]
    pub fn from_snapshot(rev: u64, snapshot: WorkspaceSnapshot) -> Self {
        let mut replica = Self::default();
        replica.apply_snapshot(rev, snapshot);
        replica
    }

    /// Replaces server-owned collections from `snapshot` and advances
    /// [`Self::edits`] to `rev`.
    pub fn apply_snapshot(&mut self, rev: u64, snapshot: WorkspaceSnapshot) {
        self.advance_rev(rev);
        self.set_projects(snapshot.projects);
        self.set_threads(snapshot.threads);
        self.set_drafts(snapshot.drafts);
        self.draft_summaries = snapshot
            .draft_summaries
            .into_iter()
            .map(|draft| (draft.id, draft))
            .collect();
        self.delegated = snapshot.delegated;
    }

    /// Advances the applied revision and expires reconciled optimistic edits.
    pub fn advance_rev(&mut self, rev: u64) {
        self.rev = rev;
        self.edits.advance(rev);
    }

    /// Applies one incremental [`WorkspaceChange`] delta.
    pub fn apply_change(&mut self, change: WorkspaceChange) {
        match change {
            WorkspaceChange::ThreadUpsert { thread } => self.upsert_thread(*thread),
            WorkspaceChange::ThreadRemoved { thread } => {
                self.remove_thread(thread);
                self.edits.threads.remove(&thread);
            }
            WorkspaceChange::ProjectUpsert { project } => self.upsert_project(*project),
            WorkspaceChange::ProjectRemoved { project } => {
                self.remove_project(&project);
                self.edits.projects.remove(&project);
            }
            WorkspaceChange::DraftUpsert { draft } => self.upsert_draft(*draft),
            WorkspaceChange::DraftRemoved { draft } => {
                self.remove_draft(draft);
            }
            WorkspaceChange::ChildUpsert { child: task } => self.upsert_child(*task),
            WorkspaceChange::ChildRemoved { thread: task } => self.remove_child(task),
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
            drafts: self.drafts.values().cloned().collect(),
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

    /// Clears all server-synchronized collections and optimistic edits.
    pub fn clear(&mut self) {
        self.rev = 0;
        self.edits.clear();
        self.projects.clear();
        self.project_order.clear();
        self.threads.clear();
        self.thread_order.clear();
        self.drafts.clear();
        self.draft_summaries.clear();
        self.delegated.clear();
    }

    // ----- Projects ----------------------------------------------------

    /// Replaces cached projects while preserving caller order.
    pub fn set_projects(&mut self, projects: Vec<Project>) {
        self.projects.clear();
        self.project_order.clear();
        self.project_order.reserve(projects.len());
        for project in projects {
            let path = project.path.clone();
            if self.projects.insert(path.clone(), project).is_none() {
                self.project_order.push(path);
            }
        }
    }

    /// Appends a project at the end of display order (e.g. scene fixtures).
    pub fn push_project(&mut self, project: Project) {
        let path = project.path.clone();
        if self.projects.insert(path.clone(), project).is_none() {
            self.project_order.push(path);
        }
    }

    /// Inserts or replaces a project and keeps display order sorted by
    /// `(name, path)`.
    pub fn upsert_project(&mut self, project: Project) {
        let path = project.path.clone();
        if self.projects.insert(path.clone(), project).is_none() {
            self.project_order.push(path);
        }
        self.project_order.sort_unstable_by(|a, b| {
            let pa = self.projects.get(a);
            let pb = self.projects.get(b);
            match (pa, pb) {
                (Some(pa), Some(pb)) => pa.name.cmp(&pb.name).then_with(|| pa.path.cmp(&pb.path)),
                _ => a.cmp(b),
            }
        });
    }

    /// Removes a project and returns its prior position and value for rollback.
    pub fn remove_project(&mut self, path: &str) -> Option<(usize, Project)> {
        let project = self.projects.remove(path)?;
        let index = self
            .project_order
            .iter()
            .position(|known| known == path)
            .unwrap_or_default();
        if index < self.project_order.len() && self.project_order[index] == path {
            self.project_order.remove(index);
        }
        Some((index, project))
    }

    /// Removes all cached projects.
    pub fn clear_projects(&mut self) {
        self.projects.clear();
        self.project_order.clear();
    }

    /// Looks up a project by its absolute path, preferring pending optimistic
    /// edits.
    #[must_use]
    pub fn project(&self, path: &str) -> Option<&Project> {
        self.edits
            .projects
            .get(path)
            .map(|edit| &edit.value)
            .or_else(|| self.projects.get(path))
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

    /// Replaces cached thread summaries while preserving caller order.
    pub fn set_threads(&mut self, threads: Vec<ThreadSummary>) {
        self.threads.clear();
        self.thread_order.clear();
        self.thread_order.reserve(threads.len());
        for thread in threads {
            let id = thread.id;
            if self.threads.insert(id, thread).is_none() {
                self.thread_order.push(id);
            }
        }
    }

    /// Inserts or updates a single thread summary in place (newest first on
    /// insert).
    pub fn upsert_thread(&mut self, thread: ThreadSummary) {
        let id = thread.id;
        if self.threads.insert(id, thread).is_none() {
            self.thread_order.insert(0, id);
        }
    }

    /// Removes one thread summary by id.
    pub fn remove_thread(&mut self, id: ThreadId) -> Option<ThreadSummary> {
        let removed = self.threads.remove(&id)?;
        self.thread_order.retain(|known| *known != id);
        Some(removed)
    }

    /// Retains only thread summaries matching `predicate`.
    pub fn retain_threads(&mut self, mut predicate: impl FnMut(&ThreadSummary) -> bool) {
        self.threads.retain(|_, thread| predicate(thread));
        self.thread_order.retain(|id| self.threads.contains_key(id));
    }

    /// Clears all cached thread summaries.
    pub fn clear_threads(&mut self) {
        self.threads.clear();
        self.thread_order.clear();
    }

    /// Looks up a thread summary by id, preferring pending optimistic edits.
    #[must_use]
    pub fn summary(&self, id: ThreadId) -> Option<&ThreadSummary> {
        self.edits
            .threads
            .get(&id)
            .map(|edit| &edit.value)
            .or_else(|| self.threads.get(&id))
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
        thread
            .parent
            .filter(|_| {
                thread
                    .parent_environment
                    .as_deref()
                    .is_none_or(|origin| Some(origin) == environment)
            })
            .and_then(|parent| self.summary(parent))
            .filter(|parent| !parent.lifecycle.archived)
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

    /// Replaces cached server drafts.
    pub fn set_drafts(&mut self, drafts: Vec<Draft>) {
        self.drafts.clear();
        for draft in drafts {
            self.drafts.insert(draft.id, draft);
        }
    }

    /// Inserts or updates one draft.
    pub fn upsert_draft(&mut self, draft: Draft) {
        self.drafts.insert(draft.id, draft);
    }

    /// Removes one draft by id.
    pub fn remove_draft(&mut self, id: DraftId) -> Option<Draft> {
        self.draft_summaries.remove(&id);
        self.drafts.remove(&id)
    }

    /// Looks up one draft by id.
    #[must_use]
    pub fn draft(&self, id: DraftId) -> Option<&Draft> {
        self.drafts.get(&id)
    }

    /// Iterates cached server drafts.
    pub fn drafts(&self) -> impl Iterator<Item = &Draft> {
        self.drafts.values()
    }

    // ----- Tasks -------------------------------------------------------

    /// Replaces cached delegated tasks.
    pub fn set_children(&mut self, delegated: Vec<ChildThread>) {
        self.delegated = delegated;
    }

    /// Inserts or updates one delegated task (newest first on insert).
    pub fn upsert_child(&mut self, task: ChildThread) {
        if let Some(existing) = self.delegated.iter_mut().find(|item| item.id == task.id) {
            *existing = task;
        } else {
            self.delegated.insert(0, task);
        }
    }

    /// Removes a delegated task by id.
    pub fn remove_child(&mut self, id: ThreadId) {
        self.delegated.retain(|task| task.id != id);
    }

    /// Cached delegated tasks.
    #[must_use]
    pub fn delegated(&self) -> &[ChildThread] {
        &self.delegated
    }

    /// Mutable access to cached delegated tasks.
    pub const fn children_mut(&mut self) -> &mut Vec<ChildThread> {
        &mut self.delegated
    }
}

#[cfg(test)]
mod tests {
    use viz_protocol::{Lifecycle, ProjectId, ProjectSettings, Shelf, ThreadStatus};

    use super::*;

    fn project(path: &str, name: &str) -> Project {
        Project {
            id: ProjectId::new(),
            settings: ProjectSettings::default(),
            path: path.into(),
            name: name.into(),
            created_at: 0,
            git: true,
            branch: None,
            partial: false,
        }
    }

    fn thread(id: u128, title: &str) -> ThreadSummary {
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
            shelf: Shelf::Active,
            attention: None,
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
                drafts: Vec::new(),
                threads: vec![thread(1, "First")],
                delegated: Vec::new(),
            },
        );
        replica.apply_change(WorkspaceChange::ProjectUpsert {
            project: Box::new(project("/a", "Alpha")),
        });
        let names: Vec<&str> = replica.projects().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Beta"]);

        replica.apply_change(WorkspaceChange::ThreadUpsert {
            thread: Box::new(thread(2, "Second")),
        });
        let titles: Vec<&str> = replica.threads().map(|t| t.title.as_str()).collect();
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
            legacy_task_ids: Vec::new(),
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
                drafts: Vec::new(),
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
                drafts: Vec::new(),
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
