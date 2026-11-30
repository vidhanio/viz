//! Pure composer, inline pill, completion drawer, home picker, and
//! command-palette state structs stored inside [`crate::model::Model`].

use std::ops::Range;

pub use viz_client::core::{AttachmentTarget, DraftAttachment, DraftData, DraftPill};
use viz_client::protocol::{EntryId, FileSearchMatch, RunId, SearchHit, ThreadId};

/// Maximum prompt characters before warning and disabling Send.
pub const PROMPT_CHAR_LIMIT: usize = 200_000;
/// Soft character threshold showing a non-blocking length caution badge.
pub const PROMPT_WARN_LIMIT: usize = 160_000;

/// Editor content captured for a reducer transition.
pub struct DraftSnapshot {
    pub text: String,
    pub pills: Vec<DraftPill>,
}

/// Kind of inline composer completion trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    /// `/command` completion (built-in actions + ACP harness commands).
    Slash,
    /// `@` workspace file and directory completion.
    File,
    /// `^` harness, model, and optional thinking-level completion.
    Model,
    /// `&` thread and delegated task completion.
    Thread,
    /// `$` skill completion (ignoring numeric currency like `$100`).
    Skill,
}

/// Parsed inline completion token at the composer caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionToken {
    /// Trigger kind.
    pub kind: CompletionKind,
    /// Byte range of the token inside the draft string.
    pub range: Range<usize>,
    /// Query text after the trigger character.
    pub query: String,
}

/// Pure snapshot of the composer editor cursor passed into completion logic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftCursor {
    /// Whether the composer input has keyboard focus.
    pub focused: bool,
    /// Selection anchor byte offset.
    pub anchor: usize,
    /// Caret focus byte offset.
    pub focus: usize,
    /// Whether the caret sits inside a code fence or inline code, where
    /// trigger characters are literal code rather than references.
    pub in_code: bool,
}

/// Pure composer completion drawer state.
#[derive(Debug, Clone, Default)]
pub struct CompletionState {
    /// Currently tracked token at the caret.
    pub token: Option<CompletionToken>,
    /// Monotonic request id matching asynchronous file search
    /// replies.
    pub request: Option<super::Ticket>,
    pub root: Option<viz_client::protocol::FileRoot>,
    /// Clock deadline for debounced server search.
    pub due: Option<f64>,
    /// Latest ranked file-search outcome for `request`.
    pub files: Option<Result<Vec<FileSearchMatch>, String>>,
    /// Query string that produced [`Self::files`], used to keep instant
    /// client-side filtered results visible while a fresh search runs.
    pub files_query: Option<String>,
    /// Highlighted row index.
    pub highlighted: usize,
    /// Explicitly chosen thinking-level index for the highlighted `^` model
    /// row (`None` uses the model's default or query-matched level).
    pub thinking_index: Option<usize>,
    /// True after pressing Escape on the current token.
    pub dismissed: bool,
}

impl CompletionState {
    /// Resets completion state and invalidates any in-flight search.
    pub fn reset(&mut self) {
        self.token = None;
        self.request = None;
        self.due = None;
        self.files = None;
        self.files_query = None;
        self.highlighted = 0;
        self.thinking_index = None;
        self.dismissed = false;
    }

    /// Updates the tracked token while keeping previous results of the same
    /// [`CompletionKind`] visible so typing never flashes empty.
    pub fn advance(&mut self, token: CompletionToken) {
        let same_kind = self
            .token
            .as_ref()
            .is_some_and(|prev| prev.kind == token.kind);
        if same_kind {
            self.token = Some(token);
            self.request = None;
            self.due = None;
            self.highlighted = 0;
            self.thinking_index = None;
            self.dismissed = false;
        } else {
            self.reset();
            self.token = Some(token);
        }
    }

    /// Whether `token` matches the currently tracked completion token.
    #[must_use]
    pub fn matches(&self, token: &CompletionToken) -> bool {
        self.token.as_ref() == Some(token)
    }

    /// Seeds a slash-command completion state for preview scenes.
    pub fn preview_slash(&mut self, query: &str, highlighted: usize) {
        self.reset();
        self.token = Some(CompletionToken {
            kind: CompletionKind::Slash,
            range: 0..query.len() + 1,
            query: query.to_owned(),
        });
        self.highlighted = highlighted;
    }

    /// Seeds a `@` file completion state for preview scenes.
    pub fn preview_files(&mut self, query: &str, files: Vec<FileSearchMatch>, highlighted: usize) {
        self.reset();
        self.token = Some(CompletionToken {
            kind: CompletionKind::File,
            range: 0..query.len() + 1,
            query: query.to_owned(),
        });
        self.files = Some(Ok(files));
        self.highlighted = highlighted;
    }

    /// Seeds a `^` model + thinking completion state for preview scenes.
    pub fn preview_models(
        &mut self,
        query: &str,
        highlighted: usize,
        thinking_index: Option<usize>,
    ) {
        self.reset();
        self.token = Some(CompletionToken {
            kind: CompletionKind::Model,
            range: 0..query.len() + 1,
            query: query.to_owned(),
        });
        self.highlighted = highlighted;
        self.thinking_index = thinking_index;
    }

    /// Seeds a `&` thread and task completion state for preview scenes.
    pub fn preview_threads(&mut self, query: &str, highlighted: usize) {
        self.reset();
        self.token = Some(CompletionToken {
            kind: CompletionKind::Thread,
            range: 0..query.len() + 1,
            query: query.to_owned(),
        });
        self.highlighted = highlighted;
    }

    /// Seeds a `$` skill completion state for preview scenes.
    pub fn preview_skills(&mut self, query: &str, highlighted: usize) {
        self.reset();
        self.token = Some(CompletionToken {
            kind: CompletionKind::Skill,
            range: 0..query.len() + 1,
            query: query.to_owned(),
        });
        self.highlighted = highlighted;
    }
}

/// Pure state of the Home hero searchable Project Picker combobox.
#[derive(Debug, Clone, Default)]
pub struct HomeProjectPickerState {
    /// Search text inside the Home project picker.
    pub query: String,
    /// Keyboard-highlighted row index.
    pub highlighted: usize,
}

/// Pure state of the Home context strip branch search combobox.
#[derive(Debug, Clone, Default)]
pub struct DraftBranchPickerState {
    /// Search text inside the draft branch picker.
    pub query: String,
    /// Keyboard-highlighted row index.
    pub highlighted: usize,
}

#[derive(Debug, Clone)]
pub struct QueuedEdit {
    pub run: RunId,
    pub ordinary: DraftData,
}

/// Typed identifier for whichever inline popover/picker menu is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picker {
    /// Unified model and options popover.
    Model,
    /// Standalone access-mode popover in the Home context strip.
    Access,
    /// Home hero searchable project combobox.
    HomeProject,
    /// Home context strip environment selector.
    HomeEnv,
    /// Home context strip worktree mode menu.
    DraftCheckout,
    /// Home context strip branch/base-ref combobox.
    DraftBranch,
    /// Active thread toolbar checkout move menu.
    ThreadCheckout,
}

/// Pure composer state: active draft, pickers, completions, and model
/// favorites.
///
/// Per-environment saved drafts and prompt recall history live in
/// [`super::EnvState`]; in-flight attachment reads live in
/// [`super::LiveSession`].
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent composer UI state flags"
)]
pub struct ComposerState {
    /// Active attachment state with an editor snapshot during draft
    /// transitions.
    pub draft: DraftData,
    pub draft_dirty: bool,
    pub draft_target: Option<(
        viz_client::protocol::DraftId,
        viz_client::protocol::DraftTarget,
    )>,
    /// Whether the composer text field currently has keyboard focus.
    pub draft_focused: bool,
    /// True while files are being dragged over the composer drop zone.
    pub drag_over: bool,
    /// Index of the image attachment open in the full-size lightbox preview.
    pub lightbox: Option<usize>,
    /// `/`, `@`, `^`, `&`, and `$` completion state.
    pub completion: CompletionState,
    /// Home project picker combobox search and highlight state.
    pub home_project: HomeProjectPickerState,
    /// Home context strip branch picker search and highlight state.
    pub draft_branch: DraftBranchPickerState,
    /// Model picker popover state.
    pub model_menu: super::ModelMenuState,
    /// Whichever inline picker menu is currently open.
    pub open_picker: Option<Picker>,
    /// User-starred model identifiers persisted in client preferences.
    pub favorite_models: Vec<String>,
    /// Active index while walking prompt history (`0` = oldest).
    pub history_cursor: Option<usize>,
    /// Unsent draft stashed when entering prompt history recall.
    pub history_stash: Option<DraftData>,
    /// Queued run currently loaded into the composer for inline editing.
    pub editing_queued: Option<QueuedEdit>,
    /// Whether queued messages past the first 3 are expanded.
    pub queued_expanded: bool,
    /// Clock deadline (`s`) until which Stop click guard suppresses accidental
    /// double-presses.
    pub stop_guard_until: Option<f64>,
}

/// Local action executable from the command palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommand {
    /// Start a new draft thread.
    NewThread,
    /// Add a project directory.
    AddProject,
    Projects,
    Settings,
    Import,
    Promote,
    Environments,
    Scratch,
    /// Show or hide the sidebar.
    Sidebar,
    /// Settle the selected thread, or reopen it once settled.
    Settle,
    /// Snooze the selected thread until a preset wake time.
    Snooze(super::SnoozePreset),
    /// End the selected thread's snooze.
    Wake,
    /// Mark the selected thread read, or unread once read.
    Read,
    /// Archive or unarchive the selected thread.
    Archive,
    /// Confirm deleting the selected thread.
    Delete,
    /// Abort the active turn.
    Stop,
}

/// Selectable row inside the command palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteChoice {
    /// A local desktop command.
    Command(PaletteCommand),
    /// Open an existing thread.
    Thread(ThreadId),
    Project(usize),
    /// Jump to a thread matched by transcript search.
    Message {
        /// Matched thread id.
        thread: ThreadId,
        /// Matched entry id.
        entry: EntryId,
    },
}

impl PaletteChoice {
    /// Stable element key for scrolling and accessibility active-descendant
    /// references.
    #[must_use]
    pub fn key(self) -> String {
        match self {
            Self::Command(command) => format!("palette-command-{command:?}"),
            Self::Project(index) => format!("palette-project-{index}"),
            Self::Thread(id) => format!("palette-thread-{id}"),
            Self::Message { thread, entry } => format!("palette-hit-{thread}-{entry}"),
        }
    }
}

/// Lifecycle of the command palette's server transcript search.
#[derive(Debug, Clone, Default)]
pub enum PaletteSearch {
    /// No query scheduled.
    #[default]
    Idle,
    /// Waiting for debounce deadline before querying the server.
    Debouncing(f64),
    /// Request in flight.
    Pending(super::Ticket),
    /// Completed with hits or an error message.
    Complete(Result<Vec<SearchHit>, String>),
}

/// Pure command palette modal state.
#[derive(Debug, Clone, Default)]
pub struct PaletteState {
    /// Whether the modal owns keyboard input.
    pub open: bool,
    pub pages: super::projects::ProjectPages,
    pub message_jump: Option<(ThreadId, viz_client::protocol::EntryId)>,
    /// Raw query text typed into the search field.
    pub query: String,
    /// Trimmed lowercase filter derived from `query`.
    pub filter: String,
    /// Keyboard-highlighted choice, if explicitly moved.
    pub active: Option<PaletteChoice>,
    /// Server transcript search phase.
    pub search: PaletteSearch,
}

impl PaletteState {
    /// Invalidates any pending transcript search.
    pub fn invalidate(&mut self) {
        self.search = PaletteSearch::Idle;
    }

    /// Completed transcript search hits, or empty while pending/errored.
    #[must_use]
    pub fn hits(&self) -> &[SearchHit] {
        match &self.search {
            PaletteSearch::Complete(Ok(hits)) => hits,
            _ => &[],
        }
    }
}
