//! One workspace replica and local editor state retained across environment
//! changes.

use std::collections::{BTreeMap, HashMap};

use viz_client::{
    core::{EntryRevisions, PendingHistory},
    protocol::{
        Entry, EntryAnchor, EntryId, GitBranch, Harness, Project, ThreadId, ThreadState,
        ThreadSummary, Worktree,
    },
    workspace::WorkspaceReplica,
};

use super::{AsyncSlot, Ticket, composer_state::DraftData, transcript::Transcript};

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
    /// Outstanding viewport request and the revisions observed while waiting.
    pending_history: Option<PendingHistory>,
    /// Per-attachment inline preview fetch lifecycle, keyed by attachment id.
    ///
    /// Decoded GPU textures live outside the pure model in `ShellWidgets`,
    /// strictly scoped to the active open thread.
    pub media_slots: HashMap<String, AsyncSlot<()>>,
    /// Newest committed revisions for entries in this thread's transcript
    /// windows. Owned by the open thread so replacing it drops the whole
    /// index.
    pub revisions: EntryRevisions,
}

impl OpenThread {
    /// Starts retaining revisions for a history page request.
    pub fn begin_history(&mut self, anchor: EntryAnchor, ticket: Ticket) {
        self.pending_history = Some(PendingHistory::new(anchor, ticket));
    }

    /// The outstanding history page request, if any.
    #[must_use]
    pub const fn pending_history(&self) -> Option<&PendingHistory> {
        self.pending_history.as_ref()
    }

    /// Drops the outstanding request and its request-scoped revisions.
    pub fn cancel_history(&mut self) {
        self.pending_history = None;
    }

    /// Drops every revision index for a transcript that is being replaced.
    pub fn forget_revisions(&mut self) {
        self.cancel_history();
        self.revisions.forget();
    }

    /// Retains revisions for installed windows and an outstanding page.
    pub fn observe_entries(&mut self, entries: &[Entry]) {
        self.revisions.observe(entries);
        if let Some(pending) = &mut self.pending_history {
            pending.observe(entries);
        }
    }

    /// Reconciles a page against installed windows and the outstanding request.
    pub fn reconcile_page(&self, entries: &mut [Entry]) {
        if let Some(pending) = &self.pending_history {
            pending.reconcile(&self.revisions, entries);
        } else {
            self.revisions.reconcile(entries);
        }
    }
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

/// Disposable server-synchronized state for the active environment.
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
    /// Editor state carried across connections to this environment.
    pub local: EnvironmentView,
}

/// Desktop-local state, including unsaved editor data and outstanding writes.
#[derive(Debug, Clone, Default)]
pub struct EnvironmentView {
    /// Drafts with local attachments or a submission to retry, parked while
    /// another draft is open.
    pub drafts: BTreeMap<viz_client::protocol::DraftId, DraftData>,
    /// The open draft's sync with the server, and unacknowledged writes.
    pub sync: viz_client::core::DraftSync,
    /// Per-thread disclosure overrides (`true` = open, `false` = closed).
    pub folds: BTreeMap<ThreadId, HashMap<String, bool>>,
    /// Sent prompt recall history keyed by thread id.
    pub prompt_history: BTreeMap<ThreadId, Vec<viz_client::protocol::Prompt>>,
}

impl EnvState {
    /// Replaces the cached projects while preserving caller order.
    pub fn set_projects(&mut self, projects: Vec<Project>) {
        self.workspace.set_projects(projects);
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

    /// Replaces the cached thread summaries while preserving caller order.
    pub fn set_threads(&mut self, threads: Vec<ThreadSummary>) {
        self.workspace.set_threads(threads);
    }

    pub fn forget_thread_view(&mut self, id: ThreadId) {
        self.local.folds.remove(&id);
        self.local.prompt_history.remove(&id);
        self.local.drafts.remove(&super::drafts::thread_draft(id));
        if self
            .open_thread
            .as_ref()
            .is_some_and(|(open, _)| *open == id)
        {
            self.open_thread = None;
        }
    }

    /// Cancels the open thread's outstanding history page request.
    pub fn cancel_pending_history(&mut self) {
        if let Some((_, open)) = &mut self.open_thread {
            open.cancel_history();
        }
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
        if !self.local.prompt_history.contains_key(&thread) {
            while self.local.prompt_history.len() >= MAX_HISTORY_THREADS {
                self.local.prompt_history.pop_first();
            }
        }
        let history = self.local.prompt_history.entry(thread).or_default();
        if history.last() != Some(&prompt) {
            history.push(prompt);
            if history.len() > MAX_HISTORY_PER_THREAD {
                let excess = history.len() - MAX_HISTORY_PER_THREAD;
                history.drain(..excess);
            }
        }
    }

    /// Looks up a thread summary by id.
    #[must_use]
    pub fn summary(&self, id: ThreadId) -> Option<&ThreadSummary> {
        self.workspace.summary(id)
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
            self.open_thread = None;
        }
        &mut self
            .open_thread
            .get_or_insert_with(|| (id, OpenThread::default()))
            .1
    }
}

#[cfg(test)]
mod tests {
    use viz_client::{
        core::RevisionWindow,
        protocol::{Entry, EntryData, EntryId, Prompt},
    };

    use super::*;

    const FIRST: ThreadId = ThreadId::from_u128(1);
    const SECOND: ThreadId = ThreadId::from_u128(2);
    const ENTRY: EntryId = EntryId::from_u128(3);

    fn entry(rev: u64) -> Entry {
        Entry {
            id: ENTRY,
            rev,
            full: None,
            data: EntryData::Prompt {
                prompt: Prompt::new("text"),
            },
        }
    }

    #[test]
    fn replacing_the_open_thread_drops_its_revision_index() {
        let mut cache = EnvState::default();
        {
            let open = cache.open_thread_mut(FIRST);
            open.revisions
                .set_window(RevisionWindow::Transcript, [ENTRY]);
            open.revisions.observe([&entry(1)]);
        }
        // A normal selection installs the new thread before a reset can call
        // `retain_open_thread`; dropping the old OpenThread must own cleanup.
        cache.open_thread_mut(SECOND);
        let open = cache.open_thread_mut(FIRST);
        let mut page = [entry(0)];

        assert!(!open.revisions.reconcile(&mut page));
    }

    #[test]
    fn closing_a_history_window_releases_its_revisions() {
        let mut cache = EnvState::default();
        let open = cache.open_thread_mut(FIRST);
        open.revisions.set_window(RevisionWindow::History, [ENTRY]);
        open.revisions.observe([&entry(1)]);
        open.revisions.clear_window(RevisionWindow::History);
        let mut page = [entry(0)];

        assert!(!open.revisions.reconcile(&mut page));
    }
}
