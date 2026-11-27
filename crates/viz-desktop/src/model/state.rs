//! Plain client-side state structs stored inside [`crate::model::Model`].
//!
//! Zero Rune types, channels, or I/O handles live here.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use viz_client::protocol::{
    AccessMode, DraftId, EntryId, Environment, Harness, OptionValue, Project, ThreadId,
    WorktreeTarget,
};

use super::{
    composer_state::AttachmentTarget,
    prefs::default_collapsed_shelves,
    sidebar::{ContextSubmenu, InlineRename, ProjectFilter, SETTLED_PAGE_SIZE},
};

/// The window's default size on launch, in points; headless renders use it too.
pub const WINDOW_SIZE: (f32, f32) = (1240.0, 760.0);
/// Default sidebar pane width in points.
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 264.0;
/// Minimum resizable sidebar width in points.
pub const SIDEBAR_MIN_WIDTH: f32 = 220.0;
/// Maximum resizable sidebar width in points.
pub const SIDEBAR_MAX_WIDTH: f32 = 440.0;
/// The server connection status shown in the sidebar footer and empty state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Trying to connect.
    Connecting,
    /// Connected to a server of this version.
    Connected {
        /// Server version string.
        version: String,
    },
    /// Not connected, and why.
    Error(String),
}

/// Direction the main pane and toolbar title move when switching threads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaneSwitch {
    /// Instant cut without spatial travel.
    #[default]
    Cut,
    /// Moving to a thread higher in the sidebar.
    Up,
    /// Moving to a thread lower in the sidebar.
    Down,
    /// Drilling into a delegated child thread.
    Into,
    /// Returning out to a parent thread.
    Out,
    /// Cross-fade (drafts or unlisted targets).
    Fade,
}

/// Monotonic identifier for one live WebSocket connection session.
///
/// `SessionId(0)` is the inactive sentinel used while disconnected or switching
/// environments so late replies from a prior connection are dropped at the
/// reducer boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

/// Maximum concurrent content-plane inline image thumbnail fetches per session.
pub const MAX_CONCURRENT_MEDIA_FETCHES: usize = 4;
/// Maximum concurrent content-plane entry hydration downloads per session.
pub const MAX_CONCURRENT_ENTRY_FETCHES: usize = 2;

/// Ephemeral per-connection session state cleared atomically whenever the
/// WebSocket drops or switches environments.
#[derive(Debug, Clone, Default)]
pub struct LiveSession {
    pub harness_request: Option<super::Ticket>,
    /// Active connection session id (`SessionId(0)` when disconnected).
    pub id: SessionId,
    /// Whether the local desktop shares the active server's machine.
    pub local_host: bool,
    /// In-flight content-plane entry hydrations keyed by `(thread, entry)`.
    pub pending_entries: HashMap<(ThreadId, EntryId), String>,
    /// Queued entry hydrations waiting for a concurrency slot.
    pub queued_entries: VecDeque<(ThreadId, String, EntryId)>,
    /// In-flight inline attachment preview fetches `(thread, attachment_id)`.
    pub pending_media: HashSet<(ThreadId, String)>,
    /// Queued inline attachment preview fetches waiting for a concurrency slot.
    pub queued_media: VecDeque<(ThreadId, String)>,
    /// In-flight local attachment reads preventing overlapping reads on one
    /// composer target.
    pub attachment_reads: HashSet<AttachmentTarget>,
}

impl LiveSession {
    /// Constructs a clean live session for `id`.
    #[must_use]
    pub fn for_session(id: SessionId) -> Self {
        Self {
            id,
            ..Self::default()
        }
    }

    /// Returns whether `(thread, entry)` is already pending or queued.
    #[must_use]
    pub fn has_entry_fetch(&self, thread: ThreadId, entry: EntryId) -> bool {
        self.pending_entries.contains_key(&(thread, entry))
            || self
                .queued_entries
                .iter()
                .any(|(t, _, e)| *t == thread && *e == entry)
    }

    /// Enqueues or starts an entry hydration up to
    /// [`MAX_CONCURRENT_ENTRY_FETCHES`], returning `true` if it should dispatch
    /// immediately.
    pub fn request_entry(&mut self, thread: ThreadId, key: String, entry: EntryId) -> bool {
        if self.has_entry_fetch(thread, entry) {
            return false;
        }
        if self.pending_entries.len() < MAX_CONCURRENT_ENTRY_FETCHES {
            self.pending_entries.insert((thread, entry), key);
            true
        } else {
            self.queued_entries.push_back((thread, key, entry));
            false
        }
    }

    /// Marks `(thread, entry)` complete and promotes the next queued hydration
    /// for `active_thread`, if any.
    pub fn finish_entry(
        &mut self,
        thread: ThreadId,
        entry: EntryId,
        active_thread: Option<ThreadId>,
    ) -> Option<(ThreadId, String, EntryId)> {
        self.pending_entries.remove(&(thread, entry));
        if self.pending_entries.len() >= MAX_CONCURRENT_ENTRY_FETCHES {
            return None;
        }
        while let Some((next_thread, next_key, next_entry)) = self.queued_entries.pop_front() {
            if active_thread != Some(next_thread) {
                continue;
            }
            self.pending_entries
                .insert((next_thread, next_entry), next_key.clone());
            return Some((next_thread, next_key, next_entry));
        }
        None
    }

    /// Enqueues or starts an inline media fetch up to
    /// [`MAX_CONCURRENT_MEDIA_FETCHES`], returning `true` if it should dispatch
    /// immediately.
    pub fn request_media(&mut self, thread: ThreadId, id: String) -> bool {
        let pair = (thread, id);
        if self.pending_media.contains(&pair) || self.queued_media.contains(&pair) {
            return false;
        }
        if self.pending_media.len() < MAX_CONCURRENT_MEDIA_FETCHES {
            self.pending_media.insert(pair);
            true
        } else {
            self.queued_media.push_back(pair);
            false
        }
    }

    /// Marks `(thread, id)` complete and promotes the next queued inline media
    /// fetch for `active_thread`, if any.
    pub fn finish_media(
        &mut self,
        thread: ThreadId,
        id: &str,
        active_thread: Option<ThreadId>,
    ) -> Option<(ThreadId, String)> {
        self.pending_media.remove(&(thread, id.to_owned()));
        if self.pending_media.len() >= MAX_CONCURRENT_MEDIA_FETCHES {
            return None;
        }
        while let Some((next_thread, next_id)) = self.queued_media.pop_front() {
            if active_thread != Some(next_thread) {
                continue;
            }
            self.pending_media.insert((next_thread, next_id.clone()));
            return Some((next_thread, next_id));
        }
        None
    }
}

/// Connection metadata shared across the desktop session.
#[derive(Debug, Clone)]
pub struct ConnectionState {
    /// Per-connection ephemeral tracking cleared atomically on disconnect or
    /// environment switch.
    pub live: LiveSession,
    /// Live WebSocket connection status.
    pub status: Status,
    /// Display endpoint string, once desktop config is read.
    pub endpoint: Option<String>,
    /// Active environment identifier, once `hello` completes or an environment
    /// switch starts.
    pub environment: Option<String>,
    /// Known environments advertised by the server.
    pub environments: Vec<Environment>,
    /// Monotonic counter incremented on environment switches to discard stale
    /// background attachment reads.
    pub epoch: u64,
}

impl Default for ConnectionState {
    fn default() -> Self {
        Self {
            live: LiveSession::default(),
            status: Status::Connecting,
            endpoint: None,
            environment: None,
            environments: Vec::new(),
            epoch: 0,
        }
    }
}

impl ConnectionState {
    /// Resets connection-ephemeral session state to `id`.
    pub fn reset_session(&mut self, id: SessionId) {
        self.live = LiveSession::for_session(id);
    }
}

/// A local draft thread whose ACP session opens on its first send.
#[derive(Debug, Clone)]
pub struct NewThread {
    /// The draft's id, shared with its server copy.
    pub id: DraftId,
    /// Chosen project path, if any.
    pub project: Option<String>,
    /// Which checkout of a Git project to run in; `None` is the project's own.
    pub worktree: Option<WorktreeTarget>,
    /// Whether `New worktree` bases on the remote-tracking ref.
    pub remote_base: bool,
    /// Explicitly chosen harness id; `None` uses the server default.
    pub harness: Option<String>,
    /// Initial ACP config option overrides.
    pub options: BTreeMap<String, OptionValue>,
    /// Access mode chosen before launch; `None` is the harness default.
    pub access: Option<AccessMode>,
    /// View projection of the pending launch, refreshed by the reducer.
    pub sending: bool,
    /// True while refreshing harness choices for this draft.
    pub loading_choices: bool,
}

impl NewThread {
    /// Starts a new local draft targeting `project`, if any.
    #[must_use]
    pub fn new(project: Option<&Project>) -> Self {
        Self {
            id: DraftId::new(),
            project: project.map(|project| project.path.clone()),
            worktree: None,
            remote_base: false,
            harness: None,
            options: BTreeMap::new(),
            access: None,
            sending: false,
            loading_choices: false,
        }
    }

    /// Updates the draft's project and clears any stale worktree selection.
    pub fn set_project(&mut self, project: Option<&Project>) {
        self.project = project.map(|project| project.path.clone());
        self.worktree = None;
        self.remote_base = false;
    }

    /// Resolves the active harness for this draft from `runners`.
    #[must_use]
    pub fn active_harness<'a>(&self, runners: &'a [Harness]) -> Option<&'a Harness> {
        runners.iter().find(|runner| {
            self.harness
                .as_deref()
                .map_or(runner.default, |id| id == runner.id)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadWatch {
    pub thread: ThreadId,
    pub generation: super::Ticket,
}

/// A replacement watch keeps its predecessor live until the new baseline.
#[derive(Debug, Clone, Copy, Default)]
pub enum WatchPhase {
    #[default]
    Closed,
    Loading {
        requested: ThreadWatch,
        previous: Option<ThreadWatch>,
    },
    Live(ThreadWatch),
}

impl WatchPhase {
    pub const fn live(self) -> Option<ThreadWatch> {
        match self {
            Self::Closed => None,
            Self::Loading { previous, .. } => previous,
            Self::Live(watch) => Some(watch),
        }
    }

    pub const fn requested(self) -> Option<ThreadWatch> {
        match self {
            Self::Loading { requested, .. } => Some(requested),
            Self::Closed | Self::Live(_) => None,
        }
    }

    pub const fn begin(&mut self, requested: ThreadWatch) {
        *self = Self::Loading {
            requested,
            previous: self.live(),
        };
    }

    pub fn fail(&mut self, requested: ThreadWatch) -> bool {
        if self.requested() != Some(requested) {
            return false;
        }
        *self = self.live().map_or(Self::Closed, Self::Live);
        true
    }
}

/// Active thread, draft, switch direction, and back/forward navigation stacks.
#[derive(Debug, Clone, Default)]
pub struct SelectionState {
    /// Currently open thread in the main pane.
    pub selected: Option<ThreadId>,
    pub watch: WatchPhase,
    /// Active unsent new-thread draft, mutually exclusive with `selected`.
    pub new_thread: Option<NewThread>,
    /// How the most recent thread change moves the main pane and title.
    pub switch: PaneSwitch,
    /// Threads left by navigating, newest last, for back navigation.
    pub back: Vec<ThreadId>,
    /// Threads popped by going back, newest last, for forward navigation.
    pub forward: Vec<ThreadId>,
}

/// Geometry and open state of a resizable split pane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneLayout {
    /// Whether the pane is currently expanded.
    pub open: bool,
    /// Current width in points.
    pub width: f32,
    /// Minimum width in points.
    pub min: f32,
    /// Maximum width in points.
    pub max: f32,
}

/// Visibility and sizing of the sidebar and details panes, plus the
/// current window dimensions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelsState {
    /// Leading workspace sidebar slot.
    pub sidebar: PaneLayout,
    /// Whether the header thread-details popover is currently open.
    pub details_open: bool,
    /// Last drawn window width in points, used for responsive layout choices.
    pub window_width: f32,
    pub window_height: f32,
}

impl PanelsState {
    /// Current window dimensions in points.
    pub const fn viewport(&self) -> [f32; 2] {
        [self.window_width, self.window_height]
    }
}

impl Default for PanelsState {
    fn default() -> Self {
        Self {
            sidebar: PaneLayout {
                open: true,
                width: SIDEBAR_DEFAULT_WIDTH,
                min: SIDEBAR_MIN_WIDTH,
                max: SIDEBAR_MAX_WIDTH,
            },
            details_open: false,
            window_width: WINDOW_SIZE.0,
            window_height: WINDOW_SIZE.1,
        }
    }
}

/// Open context menu state for a sidebar thread card.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenu {
    /// Row element key (`thread-<id>`).
    pub key: String,
    /// Pointer coordinates when opened via secondary press.
    pub point: (f32, f32),
    /// Currently expanded submenu, if any.
    pub submenu: Option<ContextSubmenu>,
}

impl ContextMenu {
    /// Creates a menu anchored at pointer position `(x, y)`.
    #[must_use]
    pub fn at(key: impl Into<String>, x: f32, y: f32) -> Self {
        Self {
            key: key.into(),
            point: (x, y),
            submenu: None,
        }
    }

    /// Creates a context menu with `submenu` expanded for scene previews.
    #[must_use]
    pub fn preview(
        key: impl Into<String>,
        x: f32,
        y: f32,
        submenu: Option<ContextSubmenu>,
    ) -> Self {
        Self {
            key: key.into(),
            point: (x, y),
            submenu,
        }
    }
}

/// Modal rename or confirmation edit initiated from the sidebar or palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarEdit {
    /// Confirm deleting a thread (keeping its worktree, if any).
    DeleteThread(ThreadId),
    /// Confirm deleting a thread together with its managed worktree.
    DeleteWithWorktree(ThreadId),
}

/// Pure sidebar UI state: project filter, triage shelf collapses, hover card,
/// inline rename, popovers, menus, and dialogs.
#[derive(Debug, Clone)]
pub struct SidebarState {
    /// Active project filter (`All`, one project path, or `NoProject`).
    pub project_filter: ProjectFilter,
    /// Whether the project filter combobox popup is open.
    pub filter_open: bool,
    /// Search query typed inside the project filter combobox.
    pub filter_query: String,
    /// Highlighted row index inside the project filter combobox.
    pub filter_active: usize,
    /// Shelf keys collapsed in the triage list (`working`, `snoozed`,
    /// `settled`).
    pub collapsed_shelves: BTreeSet<String>,
    /// Maximum number of settled threads currently shown in the Settled shelf.
    pub settled_limit: usize,
    /// Thread currently under the pointer for immediate hover quick actions.
    pub hovered_thread: Option<ThreadId>,
    /// Thread currently displaying the delayed right-anchored hover preview
    /// card.
    pub hover_card: Option<ThreadId>,
    /// Thread whose hover quick-action snooze preset popover is open.
    pub snooze_popover: Option<ThreadId>,
    /// Active inline title rename state on a thread card.
    pub inline_rename: Option<InlineRename>,
    /// Whether the footer environment switcher menu is open.
    pub env_menu: bool,
    /// Whether the footer read-only workspace/shortcuts popover is open.
    pub info_menu: bool,
    /// Open row context menu, if any.
    pub menu: Option<ContextMenu>,
    /// Active confirmation or rename dialog, if any.
    pub edit: Option<SidebarEdit>,
    /// Current text inside the active rename dialog input.
    pub edit_value: String,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            project_filter: ProjectFilter::All,
            filter_open: false,
            filter_query: String::new(),
            filter_active: 0,
            collapsed_shelves: default_collapsed_shelves(),
            settled_limit: SETTLED_PAGE_SIZE,
            hovered_thread: None,
            hover_card: None,
            snooze_popover: None,
            inline_rename: None,
            env_menu: false,
            info_menu: false,
            menu: None,
            edit: None,
            edit_value: String::new(),
        }
    }
}

impl SidebarState {
    /// Whether the collapsible shelf identified by `key` is currently open.
    #[must_use]
    pub fn is_shelf_open(&self, key: &str) -> bool {
        !self.collapsed_shelves.contains(key)
    }

    /// Whether a menu, popover, filter, or inline rename holds the pointer's
    /// attention, so thread hover previews stay closed.
    #[must_use]
    pub const fn hover_blocked(&self) -> bool {
        self.menu.is_some()
            || self.snooze_popover.is_some()
            || self.filter_open
            || self.inline_rename.is_some()
    }

    /// Closes all sidebar popovers, hover cards, inline edits, and modal
    /// dialogs.
    pub fn dismiss_overlays(&mut self) {
        self.filter_open = false;
        self.filter_query.clear();
        self.filter_active = 0;
        self.hovered_thread = None;
        self.hover_card = None;
        self.snooze_popover = None;
        self.inline_rename = None;
        self.env_menu = false;
        self.info_menu = false;
        self.menu = None;
        self.edit = None;
    }
}

/// Tool timeout ticker and window focus tracking.
#[derive(Debug, Clone)]
pub struct DisclosureState {
    /// Wall-clock timestamp in Unix ms for running tool timeout rings.
    pub tool_clock: i64,
    /// Whether the desktop window currently has OS focus.
    pub focused: bool,
}

impl Default for DisclosureState {
    fn default() -> Self {
        Self {
            tool_clock: 0,
            focused: true,
        }
    }
}
