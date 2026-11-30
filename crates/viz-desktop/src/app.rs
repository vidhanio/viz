//! Imperative shell wrapper around [`Model`]: owns Rune widget state, exposes
//! effect sinks, and funnels every UI event through [`Desktop::dispatch`].

use std::collections::HashMap;

use rune::{ImageCache, TextEdit, Tx, image::Image};
use rune_kit::{ImageZoom, ToastStack, shell::PaneState};
use tokio::sync::mpsc;

use crate::{
    composer::markdown::DraftOutline,
    effects::{self, ServerEffect},
    model::{
        DraftCursor, DraftPill, Model, PaneSwitch, SIDEBAR_DEFAULT_WIDTH, SIDEBAR_MAX_WIDTH,
        SIDEBAR_MIN_WIDTH,
    },
    motion::Switch,
    update::{self, Msg, ShellMsg},
};

mod toasts;

pub use toasts::ToastContent;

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
    /// Resizable, collapsible sidebar pane state.
    pub sidebar_pane: PaneState,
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
    pub sidebar_outline: crate::model::SidebarOutline,
    /// Last rendered theme polarity (`true` = dark), used to build composer
    /// decorations for the active theme only.
    pub last_dark: std::cell::Cell<bool>,
    pub draft_outline: DraftOutline,
    /// Effects requiring Rune [`Tx`] deferred when dispatched from a `Tx`-less
    /// callback (such as `detached_bottom` or `visible_rows`), flushed on the
    /// next `Tx`-bearing dispatch or poll.
    pub pending_tx_effects: Vec<effects::Effect>,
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
            sidebar_pane: PaneState::new(SIDEBAR_DEFAULT_WIDTH)
                .range(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH),
            toasts: ToastStack::default(),
            closed_toasts: Vec::new(),
            popup_menu: None,
            images: None,
            preview_image: None,
            open_thread_media: OpenThreadMedia::default(),
            attachment_images: crate::attachments::DraftImages::default(),
            timeline_rows: crate::timeline::TimelineRows::default(),
            sidebar_outline: crate::model::SidebarOutline::default(),
            last_dark: std::cell::Cell::new(false),
            draft_outline: DraftOutline::default(),
            pending_tx_effects: Vec::new(),
        }
    }
}

/// Root Rune application state: pure [`Model`] plus shell widgets and effect
/// sinks.
pub struct Desktop {
    /// Pure domain and client state.
    pub model: Model,
    /// Rune widget controllers synced with [`Self::model`].
    pub widgets: ShellWidgets,
    commands: mpsc::UnboundedSender<ServerEffect>,
    prefs_saver: Option<effects::prefs::PrefsSaver>,
    last_window_title: Option<&'static str>,
}

impl Desktop {
    /// Constructs a live desktop shell sending server effects to `commands`.
    #[must_use]
    pub fn new(commands: mpsc::UnboundedSender<ServerEffect>) -> Self {
        Self {
            model: Model::new(crate::model::time::now_ms()),
            widgets: ShellWidgets::default(),
            commands,
            prefs_saver: None,
            last_window_title: None,
        }
    }

    /// A detached shell with no server thread behind it, for `AppSpec::init`
    /// and headless scenes.
    #[must_use]
    pub fn detached() -> Self {
        Self::new(mpsc::unbounded_channel().0)
    }

    /// Loads persisted preferences from `$XDG_STATE_HOME/viz/desktop.json` and
    /// enables asynchronous debounced saving there.
    pub fn restore_prefs(&mut self) {
        let Some(path) = effects::prefs::default_path() else {
            return;
        };
        let prefs = effects::prefs::load(&path);
        self.prefs_saver = Some(effects::prefs::PrefsSaver::spawn(path));
        self.dispatch_local(Msg::Shell(ShellMsg::ApplyPrefs(prefs)));
    }

    /// Dispatches a message through the pure reducer and executes every
    /// returned [`crate::effects::Effect`] with access to Rune's [`Tx`].
    pub fn dispatch(&mut self, msg: Msg, tx: &mut Tx) {
        self.model.palette.pages.clock = tx.clock();
        self.dispatch_inner(msg, Some(tx));
    }

    /// Dispatches a synchronous UI message from handlers that do not receive
    /// [`Tx`].
    pub fn dispatch_local(&mut self, msg: Msg) {
        self.dispatch_inner(msg, None);
    }

    pub(crate) fn dispatch_inner(&mut self, msg: Msg, mut tx: Option<&mut Tx>) {
        let before_selected = self.model.selection.selected();
        let before_has_draft = self.model.selection.new_thread().is_some();
        let before_filter = self.model.sidebar.project_filter.clone();
        let skip_sidebar = is_hot_non_sidebar_msg(&msg, before_has_draft);
        let effects = self.reduce(msg);
        self.apply_effects(effects, tx.as_deref_mut());
        if !self.model.panels.details_open || self.model.selection.selected() != before_selected {
            self.widgets.subagent_hover = None;
        }
        if self.model.selection.selected() != before_selected
            && let Some(id) = self.model.selection.selected()
        {
            effects::platform::clear_thread_notification(id);
        }
        self.sync_open_thread_media();
        crate::requests::sync(self);
        self.decode_draft_attachments();
        crate::timeline::sync_rows(self);
        if !skip_sidebar
            || self.model.selection.selected() != before_selected
            || self.model.selection.new_thread().is_some() != before_has_draft
            || self.model.sidebar.project_filter != before_filter
        {
            self.sync_sidebar_outline();
        }
        if let Some(tx) = tx {
            self.flush_pending_tx_effects(tx);
            let title = self.model.window_title();
            if self.last_window_title != Some(title) {
                self.last_window_title = Some(title);
                tx.set_title(title);
            }
        }
    }

    /// Window focus hook called by Rune's window lifecycle.
    pub fn set_focus(&mut self, focused: bool, tx: &mut Tx) {
        if focused && let Some(id) = self.model.selection.selected() {
            effects::platform::clear_thread_notification(id);
        }
        self.dispatch(Msg::Shell(ShellMsg::WindowFocus(focused)), tx);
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
            self.model.composer.open_picker == Some(crate::model::Picker::HomeProject);
        self.widgets.draft_branch_query = TextEdit::new(&self.model.composer.draft_branch.query);
        self.widgets.draft_branch_query.focused =
            self.model.composer.open_picker == Some(crate::model::Picker::DraftBranch);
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
            self.model.composer.open_picker == Some(crate::model::Picker::Model);

        self.widgets
            .sidebar_pane
            .set_width(self.model.panels.sidebar.width);
        self.widgets
            .sidebar_pane
            .set_open(self.model.panels.sidebar.open);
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

    pub(crate) fn save_prefs(&self, prefs: crate::model::Prefs) {
        if let Some(saver) = &self.prefs_saver {
            saver.enqueue(prefs);
        }
    }

    pub(crate) fn send_command(&self, command: ServerEffect) -> Option<ServerEffect> {
        self.commands.send(command).err().map(|error| error.0)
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
            DraftOutline::parse(&mut self.widgets.draft, self.widgets.last_dark.get());
    }

    /// Re-derives the sorted sidebar triage shelves from the current model and
    /// active composer draft.
    pub(crate) fn sync_sidebar_outline(&mut self) {
        let now = self.model.clock_ms();
        self.widgets.sidebar_outline =
            crate::model::SidebarOutline::with_draft(&self.model, now, &self.widgets.draft.text);
    }

    /// Rune's input-change callback observes text. An undo can also change a
    /// pill mark while leaving its visible label identical.
    pub(crate) fn refresh_draft_marks(&mut self) -> bool {
        if self.widgets.draft_outline.marks_match(&self.widgets.draft) {
            return false;
        }
        self.update_draft_outline();
        self.dispatch_local(Msg::Composer(crate::update::ComposerMsg::DraftChanged));
        true
    }

    /// Captures a plain draft snapshot for the reducer. Edit commands apply
    /// changes to the widget after the transition.
    pub(crate) fn reduce(&mut self, msg: Msg) -> Vec<effects::Effect> {
        let snapshot = msg
            .uses_draft()
            .then(|| crate::model::composer_state::DraftSnapshot {
                text: self.widgets.draft.text.clone(),
                pills: self.widgets.draft_outline.pills.clone(),
            });
        update::update(&mut self.model, msg, snapshot)
    }
}

/// Skips rebuilding [`ShellWidgets::sidebar_outline`] only for high-frequency
/// events that cannot mutate sidebar state (live token deltas, pointer hover,
/// timeline scroll, completion polling, and clock ticks). Every other
/// transition derives the sidebar outline unconditionally, with a post-reduce
/// guard in [`Desktop::dispatch_inner`] catching selection, draft, or filter
/// changes even if a hot path ever mutates them.
fn is_hot_non_sidebar_msg(msg: &Msg, has_draft: bool) -> bool {
    use crate::update::{ComposerMsg, ServerMsg, SidebarMsg, TimelineMsg};
    match msg {
        Msg::Composer(ComposerMsg::DraftChanged) => !has_draft,
        Msg::Timeline(TimelineMsg::SetFarFromBottom(_) | TimelineMsg::TickToolClock(_))
        | Msg::Sidebar(SidebarMsg::HoverRow(_) | SidebarMsg::HoverCard(_))
        | Msg::Composer(
            ComposerMsg::SetDragOver(_)
            | ComposerMsg::PollCompletion { .. }
            | ComposerMsg::CompletionHover(_),
        )
        | Msg::Server(ServerMsg::ThreadLive { .. } | ServerMsg::ThreadView { reset: false, .. }) => {
            true
        }
        Msg::Session { msg: inner, .. } => matches!(
            inner.as_ref(),
            ServerMsg::ThreadLive { .. } | ServerMsg::ThreadView { reset: false, .. }
        ),
        _ => false,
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
