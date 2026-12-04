//! Root desktop application state built around [`viz_client::SessionHandle`]:
//! owns the client replica (`model`), Rune widget controllers (`widgets`), and
//! direct RPC/platform helpers.

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use rune::{AppHandle, ImageCache, TextEdit, Tx, image::Image};
use rune_kit::{ImageZoom, ToastStack, shell::PaneState};
use viz_client::{LiveConnection, SessionHandle, protocol::ThreadId};

use crate::{
    composer::markdown::DraftOutline,
    motion::Switch,
    prefs::PrefsSaver,
    state::{DraftCursor, DraftPill, Model, PaneSwitch, Prefs},
};

mod overlays;
mod selection;
mod sync;
mod toasts;

pub use selection::{
    DRAFT_BRANCH_LIST, DRAFT_BRANCH_SEARCH, HOME_PROJECT_LIST, HOME_PROJECT_SEARCH,
};
pub use toasts::ToastContent;

/// Default sidebar pane width in points.
const SIDEBAR_DEFAULT_WIDTH: f32 = 264.0;
/// Minimum resizable sidebar width in points.
const SIDEBAR_MIN_WIDTH: f32 = 220.0;
/// Maximum resizable sidebar width in points.
const SIDEBAR_MAX_WIDTH: f32 = 440.0;
/// Default right-hand inspector pane width in points.
const INSPECTOR_DEFAULT_WIDTH: f32 = 300.0;
/// Minimum resizable inspector width in points.
const INSPECTOR_MIN_WIDTH: f32 = 240.0;
/// Maximum resizable inspector width in points.
const INSPECTOR_MAX_WIDTH: f32 = 480.0;

/// Most decoded inline images [`OpenThreadMedia`] holds for the open thread.
///
/// Every image prompt in a long thread used to be fetched and decoded up
/// front and kept until the thread closed; a screenshot-heavy thread held
/// hundreds of textures. The timeline requests images for visible rows only,
/// so this bounds the handles to what scrolling near the viewport needs.
const MAX_DECODED_IMAGES: usize = 32;

/// GPU-decoded inline image handles strictly scoped to the currently open
/// `(environment, thread)` so switching threads immediately releases textures.
///
/// Holds at most [`MAX_DECODED_IMAGES`], evicting the image least recently
/// seen in the viewport; an evicted image that scrolls back into view is
/// fetched again.
#[derive(Default)]
pub struct OpenThreadMedia {
    env: String,
    thread: Option<viz_client::protocol::ThreadId>,
    images: HashMap<String, Image>,
    /// Decoded attachment ids, least recently visible first.
    recency: std::collections::VecDeque<String>,
}

impl OpenThreadMedia {
    /// Drops all decoded GPU handles whenever `(env, thread)` changes.
    pub fn sync(&mut self, env: &str, thread: Option<viz_client::protocol::ThreadId>) {
        if self.env != env || self.thread != thread {
            self.env.clear();
            self.env.push_str(env);
            self.thread = thread;
            self.images.clear();
            self.recency.clear();
        }
    }

    /// Marks decoded image `id` as just seen in the viewport, returning
    /// whether it is decoded.
    pub fn touch(&mut self, id: &str) -> bool {
        let Some(index) = self.recency.iter().position(|seen| seen == id) else {
            return false;
        };
        if let Some(seen) = self.recency.remove(index) {
            self.recency.push_back(seen);
        }
        true
    }

    fn insert(&mut self, id: String, image: Image) {
        if self.images.insert(id.clone(), image).is_none() {
            self.recency.push_back(id);
        } else {
            self.touch(&id);
        }
        while self.recency.len() > MAX_DECODED_IMAGES {
            if let Some(evicted) = self.recency.pop_front() {
                self.images.remove(&evicted);
            }
        }
    }

    /// Number of decoded inline image handles for the active open thread.
    #[must_use]
    pub fn len(&self) -> usize {
        self.images.len()
    }
}

/// Stateful Rune and `rune-kit` widget controllers kept outside the pure
/// [`Model`].
pub struct ShellWidgets {
    pub request_edit: TextEdit,
    pub request_step: Option<(viz_client::protocol::HarnessRequestId, usize)>,
    pub git_query: TextEdit,
    pub subagent_hover: Option<String>,
    /// Main composer text editor.
    pub draft: TextEdit,
    /// Project filter combobox search input.
    pub project_filter_query: TextEdit,
    /// Sidebar inline thread title rename input.
    pub inline_rename: TextEdit,
    /// Command palette query input.
    pub palette_query: TextEdit,
    /// Model picker search input.
    pub model_query: TextEdit,
    /// Home hero project picker search input.
    pub home_project_query: TextEdit,
    /// Home context strip branch search input.
    pub draft_branch_query: TextEdit,
    /// Attachment image lightbox zoom and pan controller.
    pub image_zoom: ImageZoom,
    /// Open file or attachment preview overlay, if any. Its text is tokenized
    /// with `rune_kit::syntax`, so it is view state, not replica state.
    pub file_preview: Option<crate::timeline::file_preview::FilePreview>,
    /// Resizable, collapsible sidebar pane: the only runtime copy of its
    /// open state and width. [`Prefs`] persists it across launches.
    pub sidebar_pane: PaneState,
    /// Resizable, collapsible right-hand inspector pane: the only runtime
    /// copy of its open state and width.
    pub inspector_pane: PaneState,
    /// Coalesced toast stack with hover and hidden-window timer pause.
    pub toasts: ToastStack<ToastContent>,
    /// Toasts whose close button was pressed, dismissed on the next poll
    /// (`rune_kit::Toast::on_close` runs without a [`Tx`]).
    pub closed_toasts: Vec<u64>,
    /// Context menu Rune asked the app to draw because the platform has no
    /// native pop-up menus (Linux): text-field Cut/Copy/Paste, selected-text
    /// Copy, and link and image menus. Answered with `Tx::resolve_popup_menu`.
    pub popup_menu: Option<rune::PopupMenuRequest>,
    /// Off-thread image decoder cache initialized in `AppSpec::setup`.
    pub images: Option<ImageCache>,
    /// Decoded image currently shown in the file/attachment preview lightbox.
    pub preview_image: Option<Image>,
    /// Decoded inline attachment images scoped strictly to the active open
    /// thread.
    pub open_thread_media: OpenThreadMedia,
    /// Decoded images for the active draft, in attachment order.
    pub attachment_images: crate::attachments::DraftImages,
    /// Derived index for the active timeline viewport.
    pub timeline_rows: crate::timeline::TimelineRows,
    /// Derived sidebar triage shelves synced on sidebar-affecting transitions.
    pub sidebar_outline: crate::state::SidebarOutline,
    /// Last rendered theme polarity (`true` = dark), used to build composer
    /// decorations for the active theme only.
    pub last_dark: std::cell::Cell<bool>,
    pub draft_outline: DraftOutline,
}

impl std::fmt::Debug for ShellWidgets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellWidgets")
            .field("sidebar_pane", &self.sidebar_pane)
            .field("images_ready", &self.images.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for ShellWidgets {
    fn default() -> Self {
        let mut draft = TextEdit::new("");
        draft.focused = true;
        Self {
            request_edit: TextEdit::new(""),
            request_step: None,
            git_query: TextEdit::new(""),
            subagent_hover: None,
            draft,
            project_filter_query: TextEdit::new(""),
            inline_rename: TextEdit::new(""),
            palette_query: TextEdit::new(""),
            model_query: TextEdit::new(""),
            home_project_query: TextEdit::new(""),
            draft_branch_query: TextEdit::new(""),
            image_zoom: ImageZoom::new(),
            file_preview: None,
            sidebar_pane: PaneState::new(SIDEBAR_DEFAULT_WIDTH)
                .range(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH),
            inspector_pane: PaneState::new(INSPECTOR_DEFAULT_WIDTH)
                .range(INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH)
                .collapsed(),
            toasts: ToastStack::default(),
            closed_toasts: Vec::new(),
            popup_menu: None,
            images: None,
            preview_image: None,
            open_thread_media: OpenThreadMedia::default(),
            attachment_images: crate::attachments::DraftImages::default(),
            timeline_rows: crate::timeline::TimelineRows::default(),
            sidebar_outline: crate::state::SidebarOutline::default(),
            last_dark: std::cell::Cell::new(false),
            draft_outline: DraftOutline::default(),
        }
    }
}

/// Root Rune application state built directly around
/// [`viz_client::SessionHandle`].
pub struct Desktop {
    /// Client and UI state.
    pub model: Model,
    /// Rune widget controllers synced with [`Self::model`].
    pub widgets: ShellWidgets,
    session_slot: Arc<OnceLock<SessionHandle>>,
    ui_slot: Arc<OnceLock<AppHandle<Self>>>,
    configure_lock: Arc<tokio::sync::Mutex<()>>,
    /// Pending debounced `SaveDraft` / `DeleteDraft` tasks, aborted when a
    /// newer edit supersedes them for the same draft.
    draft_write_tasks:
        std::collections::HashMap<viz_client::protocol::DraftId, tokio::task::AbortHandle>,
    prefs_saver: Option<PrefsSaver>,
    /// The preferences last handed to [`Self::prefs_saver`] (or restored).
    /// `PaneState` has no change callback, so the frame poll compares the
    /// panes against this snapshot to flush drags and peeks once they settle.
    persisted: Prefs,
    last_selected: Option<ThreadId>,
    last_window_title: Option<&'static str>,
}

impl Desktop {
    /// Constructs a live desktop shell bound to shared session and UI handle
    /// slots.
    #[must_use]
    pub fn new(
        session_slot: Arc<OnceLock<SessionHandle>>,
        ui_slot: Arc<OnceLock<AppHandle<Self>>>,
    ) -> Self {
        let mut desktop = Self {
            model: Model::new(crate::state::time::now_ms()),
            widgets: ShellWidgets::default(),
            session_slot,
            ui_slot,
            configure_lock: Arc::new(tokio::sync::Mutex::new(())),
            draft_write_tasks: std::collections::HashMap::new(),
            prefs_saver: None,
            persisted: Prefs::default(),
            last_selected: None,
            last_window_title: None,
        };
        desktop.persisted = desktop.prefs();
        desktop
    }

    /// A detached shell with no server thread behind it, for `AppSpec::init`
    /// and headless scenes.
    #[must_use]
    pub fn detached() -> Self {
        Self::new(Arc::new(OnceLock::new()), Arc::new(OnceLock::new()))
    }

    /// Active [`SessionHandle`], when attached to a live server runtime.
    #[must_use]
    pub fn session(&self) -> Option<&SessionHandle> {
        self.session_slot.get()
    }

    /// Rune [`AppHandle`] for posting async completions back to the UI thread.
    #[must_use]
    pub fn ui(&self) -> Option<AppHandle<Self>> {
        self.ui_slot.get().cloned()
    }

    /// Serializes `thread.configure` RPCs in arrival order.
    #[must_use]
    pub fn configure_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.configure_lock)
    }

    /// Spawns an async RPC against the currently connected [`viz_client`]
    /// session, automatically dropping stale replies if the session reconnects
    /// or switches environments before completion.
    ///
    /// Returns `false` synchronously when offline or detached.
    pub fn spawn_rpc<T, Fut, F>(&self, rpc: impl FnOnce(LiveConnection) -> Fut, on_done: F) -> bool
    where
        T: Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        F: FnOnce(&mut Self, &mut Tx, T) + Send + 'static,
    {
        let Some(handle) = self.session() else {
            return false;
        };
        let Some(live) = handle.live() else {
            return false;
        };
        let Some(rt) = handle.runtime() else {
            return false;
        };
        let Some(ui) = self.ui() else {
            return false;
        };
        let session_id = live.session;
        let fut = rpc(live);
        rt.spawn(async move {
            let result = fut.await;
            ui.update(move |desktop, tx| {
                if desktop.model.connection.live.id == session_id {
                    on_done(desktop, tx, result);
                    desktop.finish_mutation(Some(tx), false);
                }
            });
        });
        true
    }

    /// Spawns a fire-and-forget RPC and shows a warning toast on failure or
    /// offline.
    pub fn spawn_rpc_toast<T, Fut>(
        &mut self,
        title: &'static str,
        tx: Option<&mut Tx>,
        rpc: impl FnOnce(LiveConnection) -> Fut,
    ) -> bool
    where
        T: Send + 'static,
        Fut: Future<Output = viz_client::Result<T>> + Send + 'static,
    {
        let sent = self.spawn_rpc(rpc, move |desktop, tx, res| {
            if let Err(err) = res
                && !matches!(err, viz_client::Error::Closed)
            {
                desktop.show_toast(
                    tx,
                    title,
                    Some(viz_client::report(&err)),
                    crate::ui::Tone::Warning,
                );
            }
        });
        if !sent && let Some(tx) = tx {
            self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
        }
        sent
    }

    /// Spawns blocking local work (OS dialogs, clipboard, file open) on the
    /// session runtime's blocking pool and runs `on_done` on the UI thread.
    pub fn spawn_blocking<T, F, Done>(&self, work: F, on_done: Done) -> bool
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
        Done: FnOnce(&mut Self, &mut Tx, T) + Send + 'static,
    {
        let Some(rt) = self.session().and_then(SessionHandle::runtime) else {
            return false;
        };
        let Some(ui) = self.ui() else {
            return false;
        };
        rt.spawn_blocking(move || {
            let result = work();
            ui.update(move |desktop, tx| {
                on_done(desktop, tx, result);
                desktop.finish_mutation(Some(tx), false);
            });
        });
        true
    }

    /// Reconciles derived view caches and window title after a direct state
    /// mutation on [`Desktop`].
    pub fn finish_mutation(&mut self, tx: Option<&mut Tx>, skip_sidebar: bool) {
        self.reconcile_completion_scope();
        self.reconcile_git();
        self.reconcile_requests();
        let selected = self.model.selection.selected();
        let selection_changed = selected != self.last_selected;
        if selection_changed {
            self.last_selected = selected;
            self.widgets.subagent_hover = None;
            if let Some(id) = selected {
                crate::platform::clear_thread_notification(id);
            }
        }
        if !self.widgets.inspector_pane.is_open() {
            self.widgets.subagent_hover = None;
        }
        self.sync_open_thread_media();
        crate::requests::sync(self);
        self.decode_draft_attachments();
        crate::timeline::sync_rows(self);
        if !skip_sidebar || selection_changed {
            self.sync_sidebar_outline();
        }
        if let Some(tx) = tx {
            self.model.palette.pages.clock = tx.clock();
            let title = self.model.window_title();
            if self.last_window_title != Some(title) {
                self.last_window_title = Some(title);
                tx.set_title(title);
            }
        }
    }

    /// Loads persisted preferences from `$XDG_STATE_HOME/viz/desktop.json`
    /// once at startup and enables asynchronous debounced saving there.
    pub fn restore_prefs(&mut self) {
        let Some(path) = crate::prefs::default_path() else {
            return;
        };
        let prefs = crate::prefs::load(&path);
        self.prefs_saver = Some(PrefsSaver::spawn(path));
        self.apply_prefs(&prefs);
        self.finish_mutation(None, false);
    }

    /// Applies loaded preferences: model-owned ones to the model, geometry
    /// to the panes (which clamp and round it).
    fn apply_prefs(&mut self, prefs: &Prefs) {
        self.model.apply_prefs(prefs);
        let panes = [
            (
                &mut self.widgets.sidebar_pane,
                prefs.sidebar_width,
                prefs.sidebar_open,
            ),
            (
                &mut self.widgets.inspector_pane,
                prefs.inspector_width,
                prefs.inspector_open,
            ),
        ];
        for (pane, width, open) in panes {
            if let Some(width) = width {
                pane.set_width(width);
            }
            if let Some(open) = open {
                pane.set_open(open);
            }
        }
        self.persisted = self.prefs();
    }

    /// Snapshot of every client-local preference: pane geometry from the
    /// Rune panes, shelves and favorites from the model.
    fn prefs(&self) -> Prefs {
        let (sidebar, inspector) = (&self.widgets.sidebar_pane, &self.widgets.inspector_pane);
        Prefs {
            version: crate::state::prefs::PREFS_VERSION,
            sidebar_width: Some(sidebar.width()),
            sidebar_open: Some(sidebar.is_open()),
            inspector_width: Some(inspector.width()),
            inspector_open: Some(inspector.is_open()),
            collapsed_shelves: self.model.sidebar.collapsed_shelves.clone(),
            favorite_models: self.model.composer.favorite_models.clone(),
        }
    }

    /// Persists the current preferences when they differ from the last
    /// saved snapshot.
    pub(crate) fn save_prefs(&mut self) {
        let prefs = self.prefs();
        if prefs == self.persisted {
            return;
        }
        if let Some(saver) = &self.prefs_saver {
            saver.enqueue(prefs.clone());
        }
        self.persisted = prefs;
    }

    /// Flushes pane geometry that changed inside Rune (an edge drag, a
    /// collapse past the minimum, a docked peek) once no drag is in
    /// progress, and reacts to a pane that closed that way. Returns whether
    /// anything changed.
    pub(crate) fn flush_pane_prefs(&mut self, tx: &mut Tx) -> bool {
        let (sidebar, inspector) = (&self.widgets.sidebar_pane, &self.widgets.inspector_pane);
        if sidebar.is_resizing() || inspector.is_resizing() {
            return false;
        }
        let saved = &self.persisted;
        let sidebar_changed = saved.sidebar_open != Some(sidebar.is_open())
            || saved.sidebar_width != Some(sidebar.width());
        let inspector_changed = saved.inspector_open != Some(inspector.is_open())
            || saved.inspector_width != Some(inspector.width());
        if !sidebar_changed && !inspector_changed {
            return false;
        }
        if sidebar_changed && !sidebar.is_open() {
            self.model.sidebar.dismiss_overlays();
        }
        if inspector_changed && !inspector.is_open() {
            self.widgets.subagent_hover = None;
        }
        self.save_prefs();
        self.finish_mutation(Some(tx), !sidebar_changed);
        true
    }

    /// Toggles the right-hand inspector pane open or closed.
    pub fn inspector_toggle_pane(&mut self, tx: &mut Tx) {
        if self.model.selection.selected().is_none() {
            return;
        }
        self.widgets.inspector_pane.toggle();
        self.model.git.popup = None;
        if !self.widgets.inspector_pane.is_open() {
            self.widgets.subagent_hover = None;
        }
        self.save_prefs();
        self.finish_mutation(Some(tx), true);
    }

    /// Opens the right-hand inspector pane if it is currently closed.
    pub fn inspector_open_pane(&mut self, tx: &mut Tx) {
        if self.model.selection.selected().is_none() {
            return;
        }
        if !self.widgets.inspector_pane.is_open() {
            self.widgets.inspector_pane.set_open(true);
            self.model.git.popup = None;
            self.save_prefs();
            self.finish_mutation(Some(tx), true);
        }
    }

    /// Opens a local workspace directory in the OS file manager on the
    /// blocking pool.
    pub fn inspector_open_local_dir(&mut self, path: String, tx: &mut Tx) {
        if !self.model.connection.live.local_host {
            return;
        }
        let started = self.spawn_blocking(
            move || crate::platform::open_local_dir(std::path::Path::new(&path)),
            |desktop, tx, res| {
                if let Err(error) = res {
                    desktop.show_toast(
                        tx,
                        "Couldn’t open folder",
                        Some(error),
                        crate::ui::Tone::Warning,
                    );
                }
            },
        );
        if !started {
            self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
        }
    }

    /// Window focus hook called by Rune's window lifecycle.
    pub fn set_focus(&mut self, focused: bool, tx: &mut Tx) {
        self.model.disclosure.focused = focused;
        if focused && let Some(id) = self.model.selection.selected() {
            crate::platform::clear_thread_notification(id);
            if self.model.connected()
                && self
                    .model
                    .summary(id)
                    .is_some_and(|thread| thread.lifecycle.unread)
            {
                self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                    live.client
                        .request(&viz_client::protocol::TriageThread {
                            thread: id,
                            action: viz_client::protocol::TriageAction::MarkRead,
                        })
                        .await
                });
            }
        }
        self.finish_mutation(Some(tx), true);
    }

    /// Pure cursor snapshot of the main composer [`TextEdit`].
    #[must_use]
    pub fn draft_cursor(&self) -> DraftCursor {
        let draft = &self.widgets.draft;
        DraftCursor {
            focused: draft.focused,
            anchor: draft.anchor,
            focus: draft.focus,
            in_code: self.widgets.draft_outline.in_code(&draft.text, draft.focus),
        }
    }

    /// Synchronizes all Rune widget controllers from [`Self::model`] after a
    /// headless scene populates fixture state directly.
    #[cfg(debug_assertions)]
    pub fn sync_widgets_from_model(&mut self) {
        self.sync_open_thread_media();
        crate::requests::sync(self);
        self.widgets.git_query = TextEdit::new(&self.model.git.query);
        let draft = &mut self.model.composer.draft;
        let text = std::mem::take(&mut draft.text);
        let pills = std::mem::take(&mut draft.pills);
        self.replace_draft_with_pills(&text, &pills);
        self.widgets.draft.focused = self.model.composer.draft_focused;

        self.widgets.home_project_query = TextEdit::new(&self.model.composer.home_project.query);
        self.widgets.home_project_query.focused =
            self.model.composer.open_picker == Some(crate::state::Picker::HomeProject);
        self.widgets.draft_branch_query = TextEdit::new(&self.model.composer.draft_branch.query);
        self.widgets.draft_branch_query.focused =
            self.model.composer.open_picker == Some(crate::state::Picker::DraftBranch);
        self.decode_draft_attachments();

        self.widgets.project_filter_query = TextEdit::new(&self.model.sidebar.filter_query);
        self.widgets.project_filter_query.focused = self.model.sidebar.filter_open;
        if let Some(rename) = &self.model.sidebar.inline_rename {
            self.widgets.inline_rename = TextEdit::new(&rename.value);
            self.widgets.inline_rename.focused = true;
            self.widgets
                .inline_rename
                .set_selection(0, rename.value.len());
        } else {
            self.widgets.inline_rename = TextEdit::new("");
        }

        let query = self
            .model
            .palette
            .pages
            .stack
            .last()
            .map_or(&self.model.palette.query, |page| &page.query);
        self.widgets.palette_query = TextEdit::new(query);
        self.widgets.palette_query.focused = self.model.palette.open;

        self.widgets.model_query = TextEdit::new(&self.model.composer.model_menu.query);
        self.widgets.model_query.focused =
            self.model.composer.open_picker == Some(crate::state::Picker::Model);

        crate::timeline::sync_rows(self);
        self.sync_sidebar_outline();
    }

    /// Returns the decoded image for the open file/attachment preview overlay.
    #[must_use]
    pub const fn preview_image(&self) -> Option<&Image> {
        self.widgets.preview_image.as_ref()
    }

    /// Decodes fetched image bytes for the open file/attachment preview
    /// overlay.
    pub(crate) fn decode_preview_image(&mut self, media_type: &str, bytes: Vec<u8>) {
        self.widgets.image_zoom.reset();
        let Some(cache) = &mut self.widgets.images else {
            return;
        };
        let image = cache.load_mime(bytes, media_type, 2048.0, 2.0);
        self.widgets.preview_image = Some(image);
    }

    /// Drops decoded inline attachment handles if the active environment or
    /// selected thread changed.
    fn sync_open_thread_media(&mut self) {
        let env = self.model.active_env_key().to_owned();
        self.widgets
            .open_thread_media
            .sync(&env, self.model.selection.selected());
    }

    /// Returns the decoded image for a stored thread attachment in the active
    /// open thread, if decoded.
    #[must_use]
    pub fn thread_attachment_image(
        &self,
        thread: viz_client::protocol::ThreadId,
        id: &str,
    ) -> Option<&Image> {
        (self.widgets.open_thread_media.env == self.model.active_env_key()
            && self.widgets.open_thread_media.thread == Some(thread))
        .then(|| self.widgets.open_thread_media.images.get(id))
        .flatten()
    }

    /// Decodes fetched preview bytes for a stored thread attachment image when
    /// it belongs to the currently open `(environment, thread)`.
    pub(crate) fn decode_thread_attachment_image(
        &mut self,
        environment: &str,
        thread: viz_client::protocol::ThreadId,
        id: String,
        media_type: &str,
        bytes: Vec<u8>,
    ) {
        if self.model.active_env_key() != environment
            || self.model.selection.selected() != Some(thread)
        {
            return;
        }
        self.widgets
            .open_thread_media
            .sync(environment, Some(thread));
        let Some(cache) = &mut self.widgets.images else {
            return;
        };
        let image = cache.load_mime(bytes, media_type, 1024.0, 2.0);
        self.widgets.open_thread_media.insert(id, image);
    }

    /// Returns the decoded thumbnail image handle for an image attachment, if
    /// available.
    #[must_use]
    pub fn attachment_image(&self, index: usize) -> Option<&Image> {
        self.widgets.attachment_images.get(index)
    }

    pub(crate) fn decode_draft_attachments(&mut self) {
        self.widgets.attachment_images.sync(
            &self.model.composer.draft.attachments,
            &mut self.widgets.images,
        );
    }

    pub(crate) fn replace_draft_with_pills(&mut self, text: &str, pills: &[DraftPill]) {
        self.widgets.draft = crate::attachments::build_draft_edit(text, pills);
        self.update_draft_outline();
    }

    pub(crate) fn update_draft_outline(&mut self) {
        self.widgets.draft_outline =
            DraftOutline::parse(&self.widgets.draft, self.widgets.last_dark.get());
    }

    /// Applies a server-originated open-draft change to the editor widget
    /// without disturbing focus or marking the draft dirty.
    pub(crate) fn apply_remote_open_draft(&mut self) {
        let text = std::mem::take(&mut self.model.composer.draft.text);
        let pills = std::mem::take(&mut self.model.composer.draft.pills);
        if self.widgets.draft.text == text && self.widgets.draft_outline.pills == pills {
            return;
        }
        let focused = self.widgets.draft.focused;
        self.replace_draft_with_pills(&text, &pills);
        self.widgets.draft.focused = focused;
    }

    /// Saves the open draft to the server when its text, pills, or target
    /// changed since the server last saw it, or deletes it once blank.
    pub(crate) fn sync_open_draft(&mut self) {
        self.sync_open_draft_with_delay(std::time::Duration::from_millis(350));
    }

    /// Immediately flushes the open draft without waiting for the debounce
    /// delay.
    pub(crate) fn flush_open_draft(&mut self) {
        self.sync_open_draft_with_delay(std::time::Duration::ZERO);
    }

    fn sync_open_draft_with_delay(&mut self, delay: std::time::Duration) {
        if self.model.launch_sending() {
            return;
        }
        let Some((id, target)) = self.model.open_draft_target() else {
            return;
        };
        let previous = self.model.composer.draft_target.as_ref();
        if !self.model.composer.draft_dirty
            && previous.is_none_or(|(_, previous)| *previous == target)
        {
            return;
        }
        self.model.composer.draft_dirty = false;
        let snapshot = crate::state::DraftData {
            text: self.widgets.draft.text.clone(),
            pills: self.widgets.draft_outline.pills.clone(),
            ..crate::state::DraftData::default()
        };
        let prompt = crate::state::drafts::wire_prompt(&snapshot);
        if crate::state::drafts::is_blank(&prompt) {
            if self.model.composer.draft_target.take().is_some() {
                self.write_draft_with_delay(id, None, delay);
            }
        } else {
            self.model.composer.draft_target = Some((id, target.clone()));
            self.write_draft_with_delay(
                id,
                Some(viz_client::protocol::Draft {
                    id,
                    target,
                    prompt,
                    updated_at: crate::state::time::now_ms(),
                }),
                delay,
            );
        }
    }

    /// Queues a debounced draft save or delete on the server.
    pub(crate) fn write_draft(
        &mut self,
        id: viz_client::protocol::DraftId,
        draft: Option<viz_client::protocol::Draft>,
    ) {
        self.write_draft_with_delay(id, draft, std::time::Duration::ZERO);
    }

    fn write_draft_with_delay(
        &mut self,
        id: viz_client::protocol::DraftId,
        draft: Option<viz_client::protocol::Draft>,
        delay: std::time::Duration,
    ) {
        let ticket = self.model.ticket();
        self.model.cache_mut().local.draft_writes.insert(
            id,
            crate::state::drafts::DraftWrite::pending(ticket, draft.clone()),
        );
        if self.model.connected() {
            self.spawn_write_draft(id, ticket, draft, delay);
        }
    }

    pub(crate) fn abort_draft_writes(&mut self) {
        for (_, handle) in self.draft_write_tasks.drain() {
            handle.abort();
        }
    }

    pub(crate) fn spawn_write_draft(
        &mut self,
        id: viz_client::protocol::DraftId,
        ticket: crate::state::Ticket,
        draft: Option<viz_client::protocol::Draft>,
        delay: std::time::Duration,
    ) {
        if let Some(previous) = self.draft_write_tasks.remove(&id) {
            previous.abort();
        }
        let Some(handle) = self.session() else {
            return;
        };
        let Some(live) = handle.live() else {
            return;
        };
        let Some(rt) = handle.runtime() else {
            return;
        };
        let Some(ui) = self.ui() else {
            return;
        };
        let session_id = live.session;
        let task = rt.spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let res = viz_client::core::write_draft(&live.client, id, draft).await;
            ui.update(move |desktop, tx| {
                if desktop.model.connection.live.id != session_id {
                    return;
                }
                match res {
                    Ok(rev) => {
                        if desktop
                            .model
                            .cache_mut()
                            .local
                            .draft_writes
                            .get_mut(&id)
                            .is_some_and(|write| write.acknowledge(ticket, rev))
                        {
                            desktop.draft_write_tasks.remove(&id);
                        }
                    }
                    Err(viz_client::Error::Closed) => {}
                    Err(error) => {
                        let writes = &mut desktop.model.cache_mut().local.draft_writes;
                        if writes.get(&id).is_some_and(|write| write.ticket == ticket) {
                            writes.remove(&id);
                            desktop.draft_write_tasks.remove(&id);
                            desktop.show_toast(
                                tx,
                                "Couldn’t save draft change",
                                Some(viz_client::report(&error)),
                                crate::ui::Tone::Danger,
                            );
                        }
                    }
                }
                desktop.finish_mutation(Some(tx), false);
            });
        });
        self.draft_write_tasks.insert(id, task.abort_handle());
    }

    /// Re-derives the sorted sidebar triage shelves from the current model and
    /// active composer draft.
    pub(crate) fn sync_sidebar_outline(&mut self) {
        self.widgets.sidebar_outline =
            crate::state::SidebarOutline::with_draft(&self.model, &self.widgets.draft.text);
    }

    /// Rune's input-change callback observes text. An undo can also change a
    /// pill mark while leaving its visible label identical.
    pub(crate) fn refresh_draft_marks(&mut self) -> bool {
        if self.widgets.draft_outline.marks_match(&self.widgets.draft) {
            return false;
        }
        self.update_draft_outline();
        self.composer_draft_changed(None);
        true
    }
}

/// Converts the pure [`PaneSwitch`] direction to [`crate::motion::Switch`].
#[must_use]
pub const fn motion_switch(switch: PaneSwitch) -> Switch {
    match switch {
        PaneSwitch::Cut => Switch::Cut,
        PaneSwitch::Up => Switch::Up,
        PaneSwitch::Down => Switch::Down,
        PaneSwitch::Into => Switch::Into,
        PaneSwitch::Out => Switch::Out,
        PaneSwitch::Fade => Switch::Fade,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved geometry clamps into each pane's range, and what the panes
    /// then hold survives a restart unchanged.
    #[test]
    fn pane_prefs_clamp_and_survive_a_restart() {
        let mut first = Desktop::detached();
        first.apply_prefs(&Prefs {
            sidebar_width: Some(900.0),
            sidebar_open: Some(false),
            inspector_width: Some(300.4),
            inspector_open: Some(true),
            ..Prefs::default()
        });
        assert_eq!(first.widgets.sidebar_pane.width(), SIDEBAR_MAX_WIDTH);
        assert!(!first.widgets.sidebar_pane.is_open());
        assert_eq!(first.widgets.inspector_pane.width(), 300.0);
        assert!(first.widgets.inspector_pane.is_open());

        let saved = Prefs::from_bytes(first.prefs().to_json().as_bytes());
        let mut second = Desktop::detached();
        second.apply_prefs(&saved);
        assert_eq!(second.widgets.sidebar_pane, first.widgets.sidebar_pane);
        assert_eq!(second.widgets.inspector_pane, first.widgets.inspector_pane);
    }
}
