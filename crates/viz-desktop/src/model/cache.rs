//! Per-environment state: [`viz_client::workspace::WorkspaceReplica`] plus
//! desktop-owned per-environment drafts, folds, open transcript, and prompt
//! history.

use std::collections::{BTreeMap, HashMap};

use viz_client::{
    protocol::{
        EntryAnchor, EntryId, GitBranch, Harness, Project, Task, TaskId, ThreadId, ThreadState,
        ThreadSummary, Worktree,
    },
    workspace::WorkspaceReplica,
};

use super::{AsyncSlot, composer_state::DraftData, transcript::Transcript};

/// A Git project's branches and worktrees loaded on demand for checkout menus.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checkouts {
    /// Local and remote-tracking branches.
    pub branches: Vec<GitBranch>,
    /// Main and linked checkouts of the repository.
    pub worktrees: Vec<Worktree>,
}

/// Active transcript, server state, and inline media fetch status for an open
/// thread.
#[derive(Debug, Clone, Default)]
pub struct OpenThread {
    /// Committed transcript window and live uncommitted ACP tail.
    pub transcript: Transcript,
    /// Latest watched thread state, once received from the server.
    pub state: Option<ThreadState>,
    /// True after selecting the thread until its initial view arrives.
    pub loading: bool,
    /// Detached search window while the watched transcript continues updating.
    pub history: Option<HistoryWindow>,
    /// Anchor of the outstanding viewport request.
    pub history_request: Option<(EntryAnchor, super::Ticket)>,
    /// Per-attachment inline preview fetch lifecycle, keyed by attachment id.
    ///
    /// Decoded GPU textures live outside the pure model in `ShellWidgets`,
    /// strictly scoped to the active open thread.
    pub media_slots: HashMap<String, AsyncSlot<()>>,
}

/// Search-centered transcript and its exclusive forward cursor.
#[derive(Debug, Clone)]
pub struct HistoryWindow {
    pub transcript: Transcript,
    pub after: Option<EntryId>,
    /// Last layout report for the detached scroll viewport.
    pub at_bottom: Option<bool>,
}

/// Maximum cached checkout entries kept per environment.
pub(super) const MAX_CHECKOUT_CACHE: usize = 32;
/// Maximum threads retaining per-thread disclosure overrides.
pub(super) const MAX_FOLD_THREADS: usize = 64;
/// Maximum disclosure override keys stored for one thread.
pub(super) const MAX_FOLDS_PER_THREAD: usize = 256;
/// Maximum threads retaining local prompt recall history.
pub(super) const MAX_HISTORY_THREADS: usize = 64;
/// Maximum sent prompts retained per thread.
pub(super) const MAX_HISTORY_PER_THREAD: usize = 50;

/// Consolidated server-synchronized and client-local state for one environment.
#[derive(Debug, Clone, Default)]
pub struct EnvState {
    /// Indexed server workspace replica (`projects`, `threads`, `tasks`,
    /// `drafts`, and optimistic `edits`).
    pub workspace: WorkspaceReplica,
    /// Active open transcript and live state (at most one thread at a time).
    open_thread: Option<(ThreadId, OpenThread)>,
    /// Branches and worktrees keyed by project path.
    pub checkouts: BTreeMap<String, AsyncSlot<Checkouts>>,
    /// Configured ACP harnesses advertised by this environment.
    pub harnesses: Vec<Harness>,
    /// Waiting composer drafts keyed by thread id.
    pub drafts: BTreeMap<ThreadId, DraftData>,
    pub draft_writes: HashMap<viz_client::protocol::DraftId, super::drafts::DraftWrite>,
    /// Waiting drafts of threads not yet launched.
    pub launch_drafts: Vec<super::LaunchDraft>,
    /// Per-thread disclosure overrides (`true` = open, `false` = closed).
    pub folds: BTreeMap<ThreadId, HashMap<String, bool>>,
    /// Sent prompt recall history keyed by thread id.
    pub prompt_history: BTreeMap<ThreadId, Vec<viz_client::protocol::Prompt>>,
}

impl EnvState {
    /// Clears server-synchronized data when resetting or switching environments
    /// while preserving drafts (until the server's list replaces them), fold
    /// overrides, and prompt history.
    pub fn clear_server_data(&mut self) {
        self.workspace.clear();
        self.open_thread = None;
        self.checkouts.clear();
        self.harnesses.clear();
    }

    /// Replaces the cached projects while preserving caller order.
    pub fn set_projects(&mut self, projects: Vec<Project>) {
        self.workspace.set_projects(projects);
    }

    /// Appends a project at the end of the display order (for scene fixtures).
    #[cfg(debug_assertions)]
    pub fn push_project(&mut self, project: Project) {
        self.workspace.push_project(project);
    }

    /// Removes a project and returns its prior position and value for rollback.
    pub fn remove_project(&mut self, path: &str) -> Option<(usize, Project)> {
        self.workspace.remove_project(path)
    }

    /// Looks up a project by its absolute path.
    #[must_use]
    pub fn project(&self, path: &str) -> Option<&Project> {
        self.workspace.project(path)
    }

    /// Projects in display order.
    pub fn projects(&self) -> impl Iterator<Item = &Project> {
        self.workspace.projects()
    }

    /// Whether any projects are cached.
    #[must_use]
    pub fn has_projects(&self) -> bool {
        self.workspace.has_projects()
    }

    /// Removes all cached projects.
    #[cfg(debug_assertions)]
    pub fn clear_projects(&mut self) {
        self.workspace.clear_projects();
    }

    /// Replaces the cached thread summaries while preserving caller order.
    pub fn set_threads(&mut self, threads: Vec<ThreadSummary>) {
        self.workspace.set_threads(threads);
    }

    /// Inserts or replaces a project and keeps display order sorted by
    /// `(name, path)`.
    pub fn upsert_project(&mut self, project: Project) {
        self.workspace.upsert_project(project);
    }

    /// Inserts or updates a single thread summary in place without rebuilding
    /// the whole workspace snapshot.
    pub fn upsert_thread(&mut self, thread: ThreadSummary) {
        self.workspace.upsert_thread(thread);
    }

    /// Removes one thread summary and any desktop-local state for it.
    pub fn remove_thread(&mut self, id: ThreadId) -> Option<ThreadSummary> {
        let removed = self.workspace.remove_thread(id)?;
        self.folds.remove(&id);
        self.prompt_history.remove(&id);
        self.drafts.remove(&id);
        if self
            .open_thread
            .as_ref()
            .is_some_and(|(open, _)| *open == id)
        {
            self.open_thread = None;
        }
        Some(removed)
    }

    /// Inserts a checkout slot for `project` while keeping [`Self::checkouts`]
    /// bounded to [`MAX_CHECKOUT_CACHE`].
    pub fn insert_checkout(&mut self, project: String, slot: AsyncSlot<Checkouts>) {
        if !self.checkouts.contains_key(&project) {
            while self.checkouts.len() >= MAX_CHECKOUT_CACHE {
                self.checkouts.pop_first();
            }
        }
        self.checkouts.insert(project, slot);
    }

    /// Appends `prompt` to `thread`'s recall history while enforcing per-thread
    /// and total-thread bounds.
    pub fn push_prompt_history(&mut self, thread: ThreadId, prompt: viz_client::protocol::Prompt) {
        if !self.prompt_history.contains_key(&thread) {
            while self.prompt_history.len() >= MAX_HISTORY_THREADS {
                self.prompt_history.pop_first();
            }
        }
        let history = self.prompt_history.entry(thread).or_default();
        if history.last() != Some(&prompt) {
            history.push(prompt);
            if history.len() > MAX_HISTORY_PER_THREAD {
                let excess = history.len() - MAX_HISTORY_PER_THREAD;
                history.drain(..excess);
            }
        }
    }

    /// Inserts or updates a single delegated task (newest first on insert).
    pub fn upsert_task(&mut self, task: Task) {
        self.workspace.upsert_task(task);
    }

    /// Removes a delegated task by id.
    pub fn remove_task(&mut self, id: TaskId) {
        self.workspace.remove_task(id);
    }

    /// Retains only thread summaries matching `predicate`.
    #[cfg(debug_assertions)]
    pub fn retain_threads(&mut self, predicate: impl FnMut(&ThreadSummary) -> bool) {
        self.workspace.retain_threads(predicate);
    }

    /// Clears all cached thread summaries.
    #[cfg(debug_assertions)]
    pub fn clear_threads(&mut self) {
        self.workspace.clear_threads();
    }

    /// Looks up a thread summary by id.
    #[must_use]
    pub fn summary(&self, id: ThreadId) -> Option<&ThreadSummary> {
        self.workspace.summary(id)
    }

    /// Mutable lookup for a thread summary by id.
    #[cfg(debug_assertions)]
    pub fn summary_mut(&mut self, id: ThreadId) -> Option<&mut ThreadSummary> {
        self.workspace.summary_mut(id)
    }

    /// Thread summaries in display order.
    pub fn threads(&self) -> impl Iterator<Item = &ThreadSummary> {
        self.workspace.threads()
    }

    /// Number of cached threads.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.workspace.thread_count()
    }

    /// Clears any cached open transcript.
    #[cfg(debug_assertions)]
    pub fn clear_open_thread(&mut self) {
        self.open_thread = None;
    }

    /// Drops superseded watches once a new transcript snapshot arrives.
    pub fn retain_open_thread(&mut self, id: ThreadId) {
        if self
            .open_thread
            .as_ref()
            .is_some_and(|(open, _)| *open != id)
        {
            self.open_thread = None;
        }
    }

    /// Returns the open-thread cache entry for `id`, if loaded.
    #[must_use]
    pub fn open_thread(&self, id: ThreadId) -> Option<&OpenThread> {
        self.open_thread
            .as_ref()
            .and_then(|(open, state)| (*open == id).then_some(state))
    }

    /// Returns a mutable reference to the open-thread cache entry for `id`, if
    /// already loaded.
    pub fn open_thread_existing_mut(&mut self, id: ThreadId) -> Option<&mut OpenThread> {
        self.open_thread
            .as_mut()
            .and_then(|(open, state)| (*open == id).then_some(state))
    }

    /// Returns or creates the open-thread cache entry for `id`.
    pub fn open_thread_mut(&mut self, id: ThreadId) -> &mut OpenThread {
        if self
            .open_thread
            .as_ref()
            .is_none_or(|(open, _)| *open != id)
        {
            self.open_thread = Some((id, OpenThread::default()));
        }
        &mut self
            .open_thread
            .as_mut()
            .expect("open thread just inserted")
            .1
    }
}
