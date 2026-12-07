//! Plain client-side state structs stored inside [`super::Model`].
//!
//! Zero Rune types, channels, or I/O handles live here.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use viz_client::{
    WatchId,
    placement::LaunchSettings,
    protocol::{DraftId, EntryId, Environment, Project, ThreadId},
};

use super::{
    composer_state::AttachmentTarget,
    prefs::default_collapsed_shelves,
    sidebar::{ContextSubmenu, InlineRename, ProjectFilter, SETTLED_PAGE_SIZE},
};

/// The window's default size on launch, in points; headless renders use it too.
pub const WINDOW_SIZE: (f32, f32) = (1240.0, 760.0);
pub use viz_client::{SessionId, Status};

/// The thread watch requested and the one whose baseline is installed.
///
/// A replacement watch keeps its predecessor live until the new baseline
/// arrives, so only one thread feeds the pane at a time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WatchState {
    /// No thread is watched.
    #[default]
    Closed,
    /// A replacement was requested; `previous` stays live until its baseline.
    Loading {
        /// Identity of the requested watch.
        request: WatchId,
        /// The thread whose baseline is awaited.
        thread: ThreadId,
        /// The live watch kept until the baseline arrives.
        previous: Option<(WatchId, ThreadId)>,
    },
    /// The thread whose baseline is installed.
    Live {
        /// Identity of the installed watch.
        request: WatchId,
        /// The watched thread.
        thread: ThreadId,
    },
}

impl WatchState {
    /// The live watch, including a predecessor kept during a replacement.
    #[must_use]
    pub const fn live(self) -> Option<ThreadId> {
        match self {
            Self::Closed | Self::Loading { previous: None, .. } => None,
            Self::Loading {
                previous: Some((_, thread)),
                ..
            }
            | Self::Live { thread, .. } => Some(thread),
        }
    }

    /// Identity of the live watch, including a predecessor kept during a
    /// replacement.
    #[must_use]
    pub const fn live_request(self) -> Option<WatchId> {
        match self {
            Self::Closed | Self::Loading { previous: None, .. } => None,
            Self::Loading {
                previous: Some((request, _)),
                ..
            }
            | Self::Live { request, .. } => Some(request),
        }
    }

    /// The newly requested thread, if a baseline is still pending.
    #[must_use]
    pub const fn requested(self) -> Option<ThreadId> {
        match self {
            Self::Loading { thread, .. } => Some(thread),
            Self::Closed | Self::Live { .. } => None,
        }
    }

    /// Identity of the newly requested watch, if a baseline is still pending.
    #[must_use]
    pub const fn requested_id(self) -> Option<WatchId> {
        match self {
            Self::Loading { request, .. } => Some(request),
            Self::Closed | Self::Live { .. } => None,
        }
    }

    /// The newest watch: the requested one, else the live one.
    #[must_use]
    pub const fn latest(self) -> Option<ThreadId> {
        match self {
            Self::Closed => None,
            Self::Loading { thread, .. } | Self::Live { thread, .. } => Some(thread),
        }
    }

    /// Starts loading `thread`, keeping the current live watch until its
    /// baseline arrives.
    pub fn begin(&mut self, request: WatchId, thread: ThreadId) {
        *self = Self::Loading {
            request,
            thread,
            previous: self
                .live_request()
                .and_then(|request| self.live().map(|thread| (request, thread))),
        };
    }

    /// Accepts `request` as the requested watch and reports whether a change
    /// from `thread` applies now.
    pub fn accept(&mut self, request: WatchId, thread: ThreadId, baseline: bool) -> bool {
        if baseline && self.requested_id() == Some(request) && self.requested() == Some(thread) {
            *self = Self::Live { request, thread };
        }
        self.live() == Some(thread)
    }

    /// Restores the live watch after the requested baseline failed.
    ///
    /// Returns whether `request` was the pending request.
    pub fn fail(&mut self, request: WatchId) -> bool {
        if self.requested_id() != Some(request) {
            return false;
        }
        *self = self
            .live_request()
            .zip(self.live())
            .map_or(Self::Closed, |(request, thread)| Self::Live {
                request,
                thread,
            });
        true
    }

    /// Removes a watch whose thread was deleted.
    ///
    /// A matching predecessor is dropped without cancelling a pending
    /// replacement; removing the requested watch falls back to its
    /// predecessor, and removing the live watch closes the phase.
    pub fn remove(&mut self, thread: ThreadId) -> bool {
        match self {
            Self::Live { thread: live, .. } if *live == thread => {
                *self = Self::Closed;
                true
            }
            Self::Loading {
                thread: requested,
                previous,
                ..
            } if *requested == thread => {
                *self = previous.map_or(Self::Closed, |(request, thread)| Self::Live {
                    request,
                    thread,
                });
                true
            }
            Self::Loading { previous, .. }
                if previous
                    .as_ref()
                    .is_some_and(|(_, previous)| *previous == thread) =>
            {
                *previous = None;
                true
            }
            Self::Closed | Self::Live { .. } | Self::Loading { .. } => false,
        }
    }

    /// Closes the watch, dropping both the live and pending thread.
    pub const fn close(&mut self) {
        *self = Self::Closed;
    }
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

/// Maximum concurrent content-plane inline image thumbnail fetches per session.
pub const MAX_CONCURRENT_MEDIA_FETCHES: usize = 4;
/// Maximum concurrent content-plane entry hydration downloads per session.
pub const MAX_CONCURRENT_ENTRY_FETCHES: usize = 2;

/// One content-plane download of a trimmed transcript entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryFetch {
    pub thread: ThreadId,
    pub entry: EntryId,
    /// The timeline item key the entry renders under.
    pub key: String,
    pub ticket: super::Ticket,
}

/// One inline attachment preview download, admitted for the media slot
/// `(thread, id)` that `ticket` started.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaFetch {
    pub thread: ThreadId,
    /// The attachment's blob digest.
    pub id: String,
    /// The media type the prompt's reference gives the attachment. A blob
    /// keeps the type it was first stored with, which another reference to
    /// the same bytes may not share.
    pub mime: String,
    pub ticket: super::Ticket,
}

impl MediaFetch {
    fn same_slot(&self, other: &Self) -> bool {
        self.thread == other.thread && self.id == other.id
    }
}

/// What finishing one media fetch frees: the next fetch to start, and the
/// queued fetches for other threads that were dropped instead, whose slots
/// must stop showing that they load.
#[derive(Debug, Default)]
pub struct MediaPromotion {
    pub next: Option<MediaFetch>,
    pub dropped: Vec<MediaFetch>,
}

/// Ephemeral per-connection session state cleared atomically whenever the
/// connection drops or switches environments.
#[derive(Debug, Clone, Default)]
pub struct LiveSession {
    pub harness_request: Option<super::Ticket>,
    /// The request whose harness list the cache holds. A model probe issued
    /// before it is older than that list and must not replace its entry.
    pub harnesses_listed: super::Ticket,
    /// Active connection session id (`SessionId(0)` when disconnected).
    pub id: SessionId,
    /// Whether the local desktop shares the active server's machine.
    pub local_host: bool,
    /// In-flight content-plane entry hydrations keyed by `(thread, entry)`.
    pub pending_entries: HashMap<(ThreadId, EntryId), super::Ticket>,
    /// Queued entry hydrations waiting for a concurrency slot.
    pub queued_entries: VecDeque<EntryFetch>,
    /// In-flight inline attachment preview fetches, each released when its
    /// read completes, whatever the UI shows by then.
    pub pending_media: HashSet<MediaFetch>,
    /// Queued inline attachment preview fetches waiting for a concurrency slot.
    pub queued_media: VecDeque<MediaFetch>,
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
                .any(|queued| queued.thread == thread && queued.entry == entry)
    }

    /// Enqueues or starts an entry hydration up to
    /// [`MAX_CONCURRENT_ENTRY_FETCHES`], returning `true` if it should dispatch
    /// immediately.
    pub fn request_entry(&mut self, fetch: EntryFetch) -> bool {
        if self.has_entry_fetch(fetch.thread, fetch.entry) {
            return false;
        }
        if self.pending_entries.len() < MAX_CONCURRENT_ENTRY_FETCHES {
            self.pending_entries
                .insert((fetch.thread, fetch.entry), fetch.ticket);
            true
        } else {
            self.queued_entries.push_back(fetch);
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
    ) -> Option<EntryFetch> {
        self.pending_entries.remove(&(thread, entry));
        if self.pending_entries.len() >= MAX_CONCURRENT_ENTRY_FETCHES {
            return None;
        }
        while let Some(next) = self.queued_entries.pop_front() {
            if active_thread == Some(next.thread) {
                self.pending_entries
                    .insert((next.thread, next.entry), next.ticket);
                return Some(next);
            }
        }
        None
    }

    /// Enqueues or starts an inline media fetch up to
    /// [`MAX_CONCURRENT_MEDIA_FETCHES`], returning `true` if it should dispatch
    /// immediately.
    pub fn request_media(&mut self, fetch: MediaFetch) -> bool {
        if self
            .pending_media
            .iter()
            .chain(&self.queued_media)
            .any(|other| other.same_slot(&fetch))
        {
            return false;
        }
        if self.pending_media.len() < MAX_CONCURRENT_MEDIA_FETCHES {
            self.pending_media.insert(fetch);
            true
        } else {
            self.queued_media.push_back(fetch);
            false
        }
    }

    /// Releases `fetch`'s admission and promotes the next queued inline
    /// media fetch for `active_thread`, if any, dropping queued fetches for
    /// other threads on the way.
    pub fn finish_media(
        &mut self,
        fetch: &MediaFetch,
        active_thread: Option<ThreadId>,
    ) -> MediaPromotion {
        self.pending_media.remove(fetch);
        let mut promotion = MediaPromotion::default();
        if self.pending_media.len() >= MAX_CONCURRENT_MEDIA_FETCHES {
            return promotion;
        }
        while let Some(next) = self.queued_media.pop_front() {
            if active_thread == Some(next.thread) {
                self.pending_media.insert(next.clone());
                promotion.next = Some(next);
                break;
            }
            promotion.dropped.push(next);
        }
        promotion
    }
}

/// Connection metadata shared across the desktop session.
#[derive(Debug, Clone)]
pub struct ConnectionState {
    /// Per-connection ephemeral tracking cleared atomically on disconnect or
    /// environment switch.
    pub live: LiveSession,
    /// Live connection status.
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
    /// Where and how it launches.
    pub launch: LaunchSettings,
}

impl NewThread {
    /// Starts a new local draft targeting `project`, if any.
    #[must_use]
    pub fn new(project: Option<&Project>) -> Self {
        Self {
            id: DraftId::new(),
            launch: LaunchSettings {
                project: project.map(|project| project.path.clone()),
                ..LaunchSettings::default()
            },
        }
    }

    /// Updates the draft's project; its checkout inherits the new project's
    /// default.
    pub fn set_project(&mut self, project: Option<&Project>) {
        self.launch
            .set_project(project.map(|project| project.path.clone()), false);
    }
}

/// Destination currently presented in the main pane.
#[derive(Debug, Clone, Default)]
pub enum ActiveTarget {
    #[default]
    Home,
    Draft(Box<NewThread>),
    Thread(ThreadId),
}

/// Active destination, pending watch, and navigation history.
#[derive(Debug, Clone, Default)]
pub struct SelectionState {
    pub target: ActiveTarget,
    pub watch: WatchState,
    /// How the most recent thread change moves the main pane and title.
    pub switch: PaneSwitch,
    /// Threads left by navigating, newest last, for back navigation.
    pub back: Vec<ThreadId>,
    /// Threads popped by going back, newest last, for forward navigation.
    pub forward: Vec<ThreadId>,
}

impl SelectionState {
    #[must_use]
    pub const fn selected(&self) -> Option<ThreadId> {
        match self.target {
            ActiveTarget::Thread(thread) => Some(thread),
            ActiveTarget::Home | ActiveTarget::Draft(_) => None,
        }
    }

    #[must_use]
    pub fn new_thread(&self) -> Option<&NewThread> {
        match &self.target {
            ActiveTarget::Draft(draft) => Some(draft),
            ActiveTarget::Home | ActiveTarget::Thread(_) => None,
        }
    }

    pub fn new_thread_mut(&mut self) -> Option<&mut NewThread> {
        match &mut self.target {
            ActiveTarget::Draft(draft) => Some(draft),
            ActiveTarget::Home | ActiveTarget::Thread(_) => None,
        }
    }
}

/// Target element that opened a thread context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuTarget {
    /// A thread row inside the left sidebar.
    SidebarThread(ThreadId),
    /// The thread title inside the top chat header.
    HeaderThread(ThreadId),
}

impl ContextMenuTarget {
    /// Element key identifying the menu anchor.
    #[must_use]
    pub fn key(self) -> String {
        match self {
            Self::SidebarThread(id) => format!("thread-{id}"),
            Self::HeaderThread(id) => format!("header-thread-{id}"),
        }
    }
}

/// Open context menu state for a sidebar thread card or header title.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenu {
    /// Which thread surface opened the menu.
    pub target: ContextMenuTarget,
    /// Pointer coordinates when opened via secondary press.
    pub point: (f32, f32),
    /// Currently expanded submenu, if any.
    pub submenu: Option<ContextSubmenu>,
}

impl ContextMenu {
    /// Creates a menu anchored at pointer position `(x, y)`.
    #[must_use]
    pub const fn at(target: ContextMenuTarget, x: f32, y: f32) -> Self {
        Self {
            target,
            point: (x, y),
            submenu: None,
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

/// A sidebar footer popover; at most one is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterMenu {
    /// The environment switcher.
    Environments,
    /// The read-only workspace and shortcuts popover.
    Info,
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
    /// Thread currently displaying the delayed right-anchored hover preview
    /// card.
    pub hover_card: Option<ThreadId>,
    /// Active inline title rename state on a thread card.
    pub inline_rename: Option<InlineRename>,
    /// The open footer popover, if any.
    pub footer_menu: Option<FooterMenu>,
    /// Open row context menu, if any.
    pub menu: Option<ContextMenu>,
    /// Active delete confirmation dialog, if any.
    pub edit: Option<SidebarEdit>,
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
            hover_card: None,
            inline_rename: None,
            footer_menu: None,
            menu: None,
            edit: None,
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
        self.menu.is_some() || self.filter_open || self.inline_rename.is_some()
    }

    /// Closes all sidebar popovers, hover cards, inline edits, and modal
    /// dialogs.
    pub fn dismiss_overlays(&mut self) {
        self.filter_open = false;
        self.filter_query.clear();
        self.filter_active = 0;
        self.hover_card = None;
        self.inline_rename = None;
        self.footer_menu = None;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every finished fetch frees its admission, so at most
    /// [`MAX_CONCURRENT_MEDIA_FETCHES`] run and none is held after its read;
    /// queued fetches for a thread no longer shown are handed back rather
    /// than silently dropped.
    #[test]
    fn finished_media_fetches_always_free_their_admission() {
        let mut tickets = super::super::Ticket::default();
        let shown = ThreadId::from_u128(1);
        let hidden = ThreadId::from_u128(2);
        let mut fetch = |thread, id: &str| MediaFetch {
            thread,
            id: id.to_owned(),
            mime: "image/png".to_owned(),
            ticket: tickets.next(),
        };
        let mut live = LiveSession::default();
        let started: Vec<_> = (0..MAX_CONCURRENT_MEDIA_FETCHES)
            .map(|index| fetch(shown, &index.to_string()))
            .collect();
        for started in &started {
            assert!(live.request_media(started.clone()));
        }
        let elsewhere = fetch(hidden, "elsewhere");
        let next = fetch(shown, "next");
        assert!(!live.request_media(elsewhere.clone()), "queued");
        assert!(!live.request_media(next.clone()), "queued");
        assert!(
            !live.request_media(fetch(shown, "next")),
            "one fetch per slot"
        );

        let promotion = live.finish_media(&started[0], Some(shown));
        assert_eq!(promotion.next, Some(next.clone()));
        assert_eq!(promotion.dropped, [elsewhere]);
        for done in started.iter().skip(1).chain([&next]) {
            live.finish_media(done, Some(hidden));
        }
        assert!(live.pending_media.is_empty() && live.queued_media.is_empty());
    }
}
