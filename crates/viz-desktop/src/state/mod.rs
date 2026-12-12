//! The desktop's screen state and its derivations: the environment replica
//! view, selection, composer, pickers, and sidebar, as plain data with pure
//! projections.
//!
//! Rules a terminal client would need too (launch settings, submissions,
//! watches, drafts, ranking, presentation text) belong in `viz-client` or
//! `viz-transcript`, not here.

pub mod async_slot;
pub mod cache;
pub mod completion;
mod completion_match;
pub mod composer_state;
pub mod drafts;
pub use viz_client::filter;
pub mod git;
pub mod home;
pub mod model_list;
pub mod model_menu;
pub mod model_options;
pub mod overlay;
pub mod palette;
pub mod picker;
pub mod prefs;
pub mod projects;
pub mod requests;
pub mod shell;
pub mod sidebar;
pub mod sidebar_outline;
pub mod submission;
pub use viz_client::Ticket;

pub use self::async_slot::AsyncSlot;
pub mod subagents;
pub mod timeline;
pub use viz_transcript as transcript;
pub mod turns;

use std::collections::BTreeMap;

use viz_client::protocol::{
    ChildThread, Harness, Project, ThreadId, ThreadState, ThreadStatus, ThreadSummary,
};

pub use self::{
    cache::{
        Checkouts, EnvState, EnvironmentView, HistoryRequest, HistoryWindow, OpenThread,
        PendingHistory,
    },
    completion::{
        CompletionChoice, ModelEntry, SlashEntry, ThreadMentionEntry, ThreadMentionKind,
        completion_choice_at, completion_count, completion_model_choice, completion_token_at,
        matching_commands, matching_files, matching_models, matching_models_counted,
        matching_threads,
    },
    composer_state::{
        AttachmentTarget, CompletionKind, CompletionToken, ComposerState, DraftAttachment,
        DraftCursor, DraftData, DraftPill, PROMPT_CHAR_LIMIT, PROMPT_WARN_LIMIT, PaletteChoice,
        PaletteSearch, PaletteState, Picker,
    },
    home::{HomeProjectOption, draft_branch_options, home_project_options},
    model_list::{ListEmpty, ListItem, ModelRow, PickerList, picker_list},
    model_menu::{
        Catalog, ModelMenuState, ModelRef, PickerColumn, PickerScope, RailTab, catalogs,
        picker_scope,
    },
    model_options::{
        EffortColumn, EffortLevel, ExtraNav, ExtraOption, PickerNav, context_badge, effort_column,
        picker_nav, speed,
    },
    palette::{PaletteRow, palette_rows},
    picker::{
        ModelLevels, ModelPicker, OptionRole, OptionTarget, choice_group, model_name,
        provider_name, sentence_label, thinking_label,
    },
    prefs::Prefs,
    shell::{
        ConnectionState, ContextMenu, ContextMenuTarget, DisclosureState, EntryFetch, FooterMenu,
        Link, MediaFetch, NewThread, PaneSwitch, SelectionState, SessionId, SidebarEdit,
        SidebarState, WINDOW_SIZE,
    },
    sidebar::{
        ContextSubmenu, InlineRename, ProjectFilter, SETTLED_PAGE_SIZE, SHELF_SETTLED, UndoTriage,
    },
    sidebar_outline::{
        DraftPreview, ProjectFilterOption, SidebarOutline, project_filter_options, top_level,
    },
    subagents::{
        AgentStanding, SubagentCall, child_link, delegated_child, local_child, subagent_call,
        subagent_title,
    },
    timeline::{
        EntryAction, TimelineState, ToolAction, first_non_empty_line, plural, relative_path,
        split_path,
    },
    transcript::{
        CompactionRow, FailureReason, MediaRow, PlanRow, RunSummaryRow, SessionMessageRow,
        TaskResultRow, TimelineItem, ToolBadge, ToolRow, Transcript, User,
    },
    turns::{
        MessageTarget, ProjectedTurn, StreamItem, TimeSpan, TurnProgress, TurnSegment, WorkGroup,
        item_by_index, message_row, stream_items, stream_len, turn_specs_from,
    },
};

/// Default key used in per-environment maps before the server reports an
/// environment id in `hello`.
pub const DEFAULT_ENV_KEY: &str = "local";

/// Wraps a list highlight index one step forward (`down = true`) or backward
/// across `len` items, returning `None` when the list is empty.
#[must_use]
pub const fn step_index(current: Option<usize>, len: usize, down: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        Some(idx) if down => (idx % len + 1) % len,
        Some(idx) => (idx % len + len - 1) % len,
        None if down => 0,
        None => len - 1,
    })
}

/// Complete pure state of the desktop workspace.
#[derive(Debug)]
pub struct Model {
    pub requests: requests::Requests,
    pub git: git::GitState,
    /// Issues every request [`Ticket`].
    pub tickets: Ticket,
    pub submissions:
        std::collections::HashMap<submission::SubmissionKey, submission::PendingSubmission>,
    /// Connection status, endpoint, active session, and environment roster.
    pub core: viz_client::core::Core,
    pub connection: ConnectionState,
    /// The active environment's replica and open thread.
    pub cache: EnvState,
    /// Editor state of environments other than the active one.
    pub inactive_views: BTreeMap<String, EnvironmentView>,
    /// Active thread or draft and back/forward history.
    pub selection: SelectionState,
    /// Sidebar filter, mode, collapses, menus, and dialogs.
    pub sidebar: SidebarState,
    /// Composer draft, saved drafts, completions, pickers, and favorites.
    pub composer: ComposerState,
    /// Command palette modal state.
    pub palette: PaletteState,
    /// Timeline disclosure toggles, tool clock, and window focus.
    pub disclosure: DisclosureState,
    /// Per-thread timeline fold memory, scroll tracking, and chunk
    /// loads.
    pub timeline: TimelineState,
    /// The directory the desktop started in, which places new threads the
    /// user starts without choosing a project.
    pub launch_dir: std::path::PathBuf,
}

impl Default for Model {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Model {
    /// Constructs a clean initial model with `tool_clock` initialized to `now`.
    #[must_use]
    pub fn new(now_ms: i64) -> Self {
        Self {
            git: git::GitState::default(),
            tickets: Ticket::default(),
            submissions: std::collections::HashMap::new(),
            core: viz_client::core::Core::default(),
            connection: ConnectionState::default(),
            cache: EnvState::default(),
            inactive_views: BTreeMap::new(),
            selection: SelectionState::default(),
            sidebar: SidebarState::default(),
            composer: ComposerState::default(),
            requests: requests::Requests::default(),
            palette: PaletteState::default(),
            disclosure: DisclosureState {
                tool_clock: now_ms,
                ..DisclosureState::default()
            },
            timeline: TimelineState::default(),
            launch_dir: std::path::PathBuf::new(),
        }
    }

    /// A new draft for a thread the user starts without choosing a project:
    /// placed from [`Self::launch_dir`] as the TUI and CLI place theirs.
    #[must_use]
    pub fn draft_here(&self) -> NewThread {
        let (project, register) = viz_client::placement::resolve(
            self.core.workspace().projects(),
            &self.launch_dir,
            None,
            self.core.same_host(),
        );
        let mut draft = NewThread::new(None);
        draft.launch.set_project(project, register);
        draft
    }

    /// Identity used for local editor state and pending submissions.
    #[must_use]
    pub fn active_env_key(&self) -> &str {
        self.core.environment().unwrap_or(DEFAULT_ENV_KEY)
    }

    /// Whether `env_id` refers to the local server environment advertised in
    /// `hello` (or the default fallback before `hello` arrives).
    #[must_use]
    pub fn is_local_env(&self, env_id: &str) -> bool {
        self.core
            .environments()
            .iter()
            .find(|env| env.id == env_id)
            .map_or_else(
                || env_id == DEFAULT_ENV_KEY,
                |env| env.status == viz_client::protocol::EnvironmentStatus::Local,
            )
    }

    /// Current model clock in Unix ms, kept deterministic in headless scenes
    /// and ticked from `main::poll` in live windows.
    #[must_use]
    pub const fn clock_ms(&self) -> i64 {
        self.disclosure.tool_clock
    }

    /// Whether a collapsible timeline fold `key` on the active environment and
    /// thread is currently open.
    #[must_use]
    pub fn is_fold_open(&self, key: &str, default_open: bool) -> bool {
        let folds = self
            .selection
            .selected()
            .map_or(Some(&self.timeline.draft_folds), |id| {
                self.cache.local.folds.get(&id)
            });
        folds
            .and_then(|folds| folds.get(key).copied())
            .unwrap_or(default_open)
    }

    /// Sets an explicit open/closed state for `key` on the active environment
    /// and `thread`, bumping [`TimelineState::fold_rev`] while keeping fold
    /// maps bounded.
    pub fn set_fold(&mut self, thread: Option<ThreadId>, key: String, open: bool) {
        if let Some(id) = thread {
            let cache = &mut self.cache;
            if !cache.local.folds.contains_key(&id) {
                while cache.local.folds.len() >= cache::MAX_FOLD_THREADS {
                    cache.local.folds.pop_first();
                }
            }
            let map = cache.local.folds.entry(id).or_default();
            if !map.contains_key(&key) && map.len() >= cache::MAX_FOLDS_PER_THREAD {
                map.clear();
            }
            map.insert(key, open);
        } else {
            if !self.timeline.draft_folds.contains_key(&key)
                && self.timeline.draft_folds.len() >= cache::MAX_FOLDS_PER_THREAD
            {
                self.timeline.draft_folds.clear();
            }
            self.timeline.draft_folds.insert(key, open);
        }
        self.timeline.bump_fold_rev();
    }

    /// Active environment's state.
    #[must_use]
    pub fn environment_view_mut(&mut self, environment: String) -> &mut EnvironmentView {
        if self.active_env_key() == environment {
            &mut self.cache.local
        } else {
            self.inactive_views.entry(environment).or_default()
        }
    }

    /// Park the previous environment's editor state when the core changes
    /// focus.
    pub fn swap_environment_view(&mut self, previous: &str) {
        let environment = self.active_env_key().to_owned();
        if previous != environment {
            let previous = previous.to_owned();
            let local = self.inactive_views.remove(&environment).unwrap_or_default();
            self.inactive_views
                .insert(previous, std::mem::take(&mut self.cache.local));
            self.cache = EnvState::default();
            self.cache.local = local;
        }
    }

    /// Whether the client is connected to a server.
    #[must_use]
    pub const fn connected(&self) -> bool {
        matches!(self.core.link(), Link::Online(_))
    }

    /// Delegated tasks in the active environment.
    #[must_use]
    pub fn delegated(&self) -> &[ChildThread] {
        self.core.workspace().delegated()
    }

    /// Harnesses advertised by the active environment.
    #[must_use]
    pub fn harnesses(&self) -> &[Harness] {
        &self.cache.harnesses
    }

    /// Branches and worktrees loaded for `project_path`, if ready.
    #[must_use]
    pub fn checkouts(&self, project_path: &str) -> Option<&Checkouts> {
        self.cache
            .checkouts
            .get(project_path)
            .and_then(AsyncSlot::as_ready)
    }

    /// Cached open-thread record for the currently selected thread.
    #[must_use]
    pub fn open_thread(&self) -> Option<&OpenThread> {
        let id = self.selection.selected()?;
        self.cache.open_thread(id)
    }

    /// Transcript of the selected thread, if loaded.
    #[must_use]
    pub fn transcript(&self) -> Option<&Transcript> {
        self.open_thread().map(|open| {
            open.history
                .as_ref()
                .map_or(&open.transcript, |window| &window.transcript)
        })
    }

    /// Watched thread state for the selected thread, if received.
    #[must_use]
    pub fn thread_state(&self) -> Option<&ThreadState> {
        self.open_thread().and_then(|open| open.state.as_ref())
    }

    /// Whether the selected thread's initial transcript has not yet arrived.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.open_thread().is_some_and(|open| open.loading)
    }

    /// Whether an older page of entries is currently being fetched.
    #[must_use]
    pub fn history_request(&self) -> Option<viz_client::protocol::EntryAnchor> {
        let pending = self.open_thread()?.pending_history.as_ref()?;
        Some(pending.request().anchor)
    }

    /// Whether the viewport is showing a detached search window.
    #[must_use]
    pub fn detached(&self) -> bool {
        self.open_thread()
            .is_some_and(|open| open.history.is_some())
    }

    /// Stable element key of the active timeline scroll viewport.
    #[must_use]
    pub fn timeline_page_key(&self) -> String {
        match &self.selection.target {
            shell::ActiveTarget::Thread(id) if self.detached() => format!("history-{id}"),
            shell::ActiveTarget::Thread(id) => format!("page-{id}"),
            shell::ActiveTarget::Draft(draft) => format!("page-draft-{}", draft.id),
            shell::ActiveTarget::Home => "page-none".to_owned(),
        }
    }

    /// Summary of `thread` in the active environment, once listed.
    #[must_use]
    pub fn summary(&self, thread: ThreadId) -> Option<&ThreadSummary> {
        self.core.workspace().summary(thread)
    }

    /// Display title for `thread` in the sidebar and header.
    #[must_use]
    pub fn title(&self, thread: ThreadId) -> &str {
        self.summary(thread).map_or("New thread", thread_title)
    }

    /// Project path of the active draft or selected thread.
    #[must_use]
    pub fn project_path(&self) -> Option<&str> {
        if let Some(thread) = self.selection.new_thread() {
            return thread.launch.project.as_deref();
        }
        let id = self.selection.selected()?;
        self.summary(id).map_or_else(
            || {
                self.thread_state()
                    .and_then(|thread| thread.project.as_deref())
            },
            |summary| summary.project.as_deref(),
        )
    }

    /// Project record for the active draft or selected thread.
    #[must_use]
    pub fn project(&self) -> Option<&Project> {
        let path = self.project_path()?;
        self.core.workspace().project(path)
    }

    /// Whether the currently selected thread has an active running turn.
    #[must_use]
    pub fn busy(&self) -> bool {
        matches!(
            self.thread_state().map(|thread| thread.status),
            Some(ThreadStatus::Working)
        )
    }

    #[must_use]
    pub fn launch_sending(&self) -> bool {
        self.selection
            .new_thread()
            .is_some_and(|draft| self.submission_pending(AttachmentTarget::Draft(draft.id)))
    }

    fn submission_pending(&self, target: AttachmentTarget) -> bool {
        self.submissions
            .keys()
            .any(|key| key.environment == self.active_env_key() && key.target == target)
    }

    pub fn editable_launch(&mut self) -> Option<&mut NewThread> {
        if self.launch_sending() {
            return None;
        }
        self.selection.new_thread_mut()
    }

    /// Returns the editable launch draft, promoting connected
    /// [`shell::ActiveTarget::Home`] to a fresh [`NewThread`] draft on demand.
    pub fn ensure_editable_launch(&mut self) -> Option<&mut NewThread> {
        if self.launch_sending() {
            return None;
        }
        if self.connected() && matches!(self.selection.target, shell::ActiveTarget::Home) {
            self.selection.target = shell::ActiveTarget::Draft(Box::new(self.draft_here()));
        }
        self.selection.new_thread_mut()
    }

    /// Current composer target accepting attachments, if ready.
    #[must_use]
    pub fn attachment_target(&self) -> Option<AttachmentTarget> {
        if !self.connected() {
            return None;
        }
        if let Some(thread) = self.selection.new_thread() {
            return (!self.launch_sending()).then_some(AttachmentTarget::Draft(thread.id));
        }
        self.thread_state()?;
        let thread = self.selection.selected()?;
        Some(AttachmentTarget::Thread(thread))
    }

    /// Whether the composer can start attaching files right now.
    #[must_use]
    pub fn can_attach(&self) -> bool {
        self.attachment_target()
            .is_some_and(|target| !self.connection.live.attachment_reads.contains(&target))
    }

    /// Whether the active surface (open thread, draft, or connected Home) can
    /// accept dropped, pasted, or picked attachments.
    #[must_use]
    pub fn can_attach_here(&self) -> bool {
        self.can_attach()
            || (self.connected() && matches!(self.selection.target, shell::ActiveTarget::Home))
    }

    /// Whether the composer can submit the current draft.
    #[must_use]
    pub fn can_send(&self, text: &str) -> bool {
        if text.chars().count() > PROMPT_CHAR_LIMIT {
            return false;
        }
        if text.trim().is_empty() {
            return false;
        }
        if self.submissions.keys().any(|key| {
            key.environment == self.active_env_key() && self.attachment_target() == Some(key.target)
        }) {
            return false;
        }
        let ready = if self.selection.new_thread().is_some() || self.selection.selected().is_some()
        {
            self.can_attach()
        } else {
            self.connected()
                && self.core.workspace().has_projects()
                && self.connection.live.harness_request.is_none()
                && self.resolve_launch_harness(None).is_some()
        };
        ready
            && self.selection.new_thread().is_none_or(|thread| {
                self.connection.live.harness_request.is_none()
                    && self.resolve_launch_harness(Some(thread)).is_some()
            })
    }

    /// The harness a launch draft or the Home composer would start, as
    /// [`viz_client::placement::launch_harness`] resolves it.
    #[must_use]
    pub fn resolve_launch_harness(&self, draft: Option<&NewThread>) -> Option<&Harness> {
        viz_client::placement::launch_harness(
            draft.and_then(|thread| thread.launch.harness.as_deref()),
            self.harnesses(),
        )
    }

    /// Whether any non-archived thread in the active environment is unread.
    #[must_use]
    pub fn has_unread(&self) -> bool {
        self.core
            .workspace()
            .threads()
            .any(|thread| thread.lifecycle.unread && !thread.lifecycle.archived)
    }

    /// Window title reflecting connection and active thread run state.
    #[must_use]
    pub fn window_title(&self) -> &'static str {
        match (
            self.core.link(),
            self.thread_state().map(|thread| thread.status),
        ) {
            (Link::Incompatible(_), _) => "viz — Incompatible",
            (Link::Failed(_), _) => "viz — Offline",
            (Link::Connecting, _) => "viz — Connecting",
            (_, Some(ThreadStatus::Working)) => "viz — Working",
            (_, Some(ThreadStatus::Failed)) => "viz — Failed",
            _ => "viz",
        }
    }

    /// Whether `thread` was delegated, directly or indirectly, by `ancestor`.
    #[must_use]
    pub fn descends(&self, thread: ThreadId, ancestor: ThreadId) -> bool {
        let mut seen = 0;
        let limit = self.core.workspace().thread_count();
        let mut at = self.summary(thread).and_then(|summary| summary.parent);
        while let Some(parent) = at {
            if parent == ancestor {
                return true;
            }
            seen += 1;
            if seen > limit {
                return false;
            }
            at = self.summary(parent).and_then(|summary| summary.parent);
        }
        false
    }

    /// Spatial travel direction for switching from `from` to `to`, by where
    /// their top-level threads sit in the rendered `outline`.
    #[must_use]
    pub fn switch_direction(
        &self,
        outline: &SidebarOutline,
        from: ThreadId,
        to: ThreadId,
    ) -> PaneSwitch {
        if self.descends(to, from) {
            return PaneSwitch::Into;
        }
        if self.descends(from, to) {
            return PaneSwitch::Out;
        }
        let environment = self.core.environment();
        let from = top_level(self.core.workspace(), from, environment);
        let to = top_level(self.core.workspace(), to, environment);
        match outline.positions(from, to) {
            (Some(previous), Some(next)) if next > previous => PaneSwitch::Down,
            (Some(previous), Some(next)) if next < previous => PaneSwitch::Up,
            _ => PaneSwitch::Fade,
        }
    }

    /// Applies the model-owned preferences (collapsed shelves and favorite
    /// models) loaded at startup. Pane geometry belongs to the Rune pane
    /// widgets, which the app restores itself.
    pub fn apply_prefs(&mut self, prefs: &Prefs) {
        self.sidebar
            .collapsed_shelves
            .clone_from(&prefs.collapsed_shelves);
        self.composer
            .favorite_models
            .clone_from(&prefs.favorite_models);
    }
}

/// Display title of a thread summary, falling back to `"New thread"`.
#[must_use]
pub fn thread_title(thread: &ThreadSummary) -> &str {
    if !thread.title.is_empty() {
        return &thread.title;
    }
    "New thread"
}

/// Resolves a worktree's display label from cached checkouts or falls back to
/// its directory basename.
#[must_use]
pub fn worktree_label(checkouts: Option<&Checkouts>, path: &str) -> String {
    checkouts
        .and_then(|checkouts| {
            checkouts
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)
        })
        .and_then(|worktree| worktree.branch.clone())
        .unwrap_or_else(|| {
            std::path::Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(path)
                .to_owned()
        })
}
