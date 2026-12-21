//! Shared UI-neutral action vocabulary and static metadata registry.
//!
//! UIs use [`ACTIONS`] to drive keymaps, the command palette, and searchable
//! help without duplicating titles, categories, descriptions, slash aliases,
//! or availability rules.

/// One discrete client action offered by viz UIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    /// Start a new thread.
    NewThread,
    /// Submit the composer prompt.
    SubmitPrompt,
    /// Focus the workspace sidebar.
    FocusSidebar,
    /// Focus the transcript timeline.
    FocusTimeline,
    /// Focus the composer.
    FocusComposer,
    /// Edit the composer in `$VISUAL`/`$EDITOR`.
    EditInEditor,
    /// Quit the client.
    Quit,
    /// Stop the running turn.
    StopTurn,
    /// Interrupt the running turn or leave the client.
    Interrupt,
    /// Load older transcript entries.
    LoadOlder,
    /// Expand or collapse the focused tool or thought block.
    ToggleExpanded,
    /// Rename the active thread.
    RenameThread,
    /// Archive the active thread.
    ArchiveThread,
    /// Unarchive the active thread.
    UnarchiveThread,
    /// Toggle the active thread's unread marker.
    ToggleUnread,
    /// Delete the active thread.
    DeleteThread,
    /// Fork the active thread into a new thread.
    ForkThread,
    /// Answer the pending question form.
    AnswerQuestion,
    /// Decline the pending question form.
    DeclineQuestion,
    /// Close the active tab.
    CloseTab,
    /// Close every tab except the active one.
    CloseOtherTabs,
    /// Focus the next open tab.
    NextTab,
    /// Focus the previous open tab.
    PrevTab,
    /// Toggle the left sidebar panel.
    ToggleSidebar,
    /// Toggle the right context panel.
    ToggleContextPanel,
    /// Open the harness and model picker.
    OpenModelPicker,
    /// Open the thinking-level picker.
    OpenThinkingPicker,
    /// Open the harness picker.
    OpenHarnessPicker,
    /// Open the custom harness options picker.
    OpenOptionsPicker,
    /// Re-probe the configured harness catalog.
    RefreshCatalog,
    /// Open the worktree picker.
    OpenWorktreePicker,
    /// Open subscription usage limits.
    OpenUsage,
    /// Search every thread's transcript.
    SearchThreads,
    /// Attach a local file to the next prompt.
    AttachFile,
    /// Remove a pending attachment.
    DetachFile,
    /// Open the fuzzy command palette.
    OpenCommandPalette,
    /// Open the searchable keybindings/help overlay.
    OpenHelp,
    /// Open the searchable keybindings overlay.
    OpenKeybindings,
}

/// Grouping used by the command palette and help overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ActionCategory {
    /// Thread-independent workspace and composer actions.
    Workspace,
    /// Actions on the active thread or its turn.
    Thread,
    /// Tab-strip actions.
    Tab,
    /// Panel visibility actions.
    Panel,
    /// Picker and navigation-dialog actions.
    Picker,
    /// Command-palette actions.
    Palette,
    /// Help and keybinding-overlay actions.
    Help,
}

impl ActionCategory {
    /// Human-readable category title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Workspace => "Workspace",
            Self::Thread => "Thread",
            Self::Tab => "Tab",
            Self::Panel => "Panel",
            Self::Picker => "Picker",
            Self::Palette => "Palette",
            Self::Help => "Help",
        }
    }
}

/// Current application state used to decide whether an action is available.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each field mirrors an independent client state flag"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActionContext {
    /// A thread is selected.
    pub has_thread: bool,
    /// The selected thread has a running turn.
    pub thread_working: bool,
    /// The selected thread has a pending elicitation question.
    pub has_question: bool,
    /// The selected thread is archived.
    pub thread_archived: bool,
    /// The selected thread is marked unread.
    pub thread_unread: bool,
    /// The composer has pending attachments.
    pub has_attachments: bool,
    /// At least one tab is open.
    pub has_tabs: bool,
    /// There is an active tab.
    pub has_active_tab: bool,
    /// More than one tab is open.
    pub multiple_tabs: bool,
    /// More than one environment is configured.
    pub multi_env: bool,
}

/// Metadata for one [`Action`].
#[derive(Debug, Clone, Copy)]
pub struct ActionSpec {
    pub action: Action,
    pub title: &'static str,
    pub category: ActionCategory,
    pub description: &'static str,
    /// Slash alias when this action is also one of the five local slash
    /// commands.
    pub slash: Option<&'static str>,
    /// Availability predicate evaluated against the current [`ActionContext`].
    pub available: fn(&ActionContext) -> bool,
}

impl ActionSpec {
    /// Whether this action can run in `context`.
    #[must_use]
    pub fn is_available(&self, context: &ActionContext) -> bool {
        (self.available)(context)
    }

    /// Whether `name` (without leading slash) matches this action's slash
    /// alias, ignoring ASCII case.
    #[must_use]
    pub fn named(&self, name: &str) -> bool {
        self.slash
            .is_some_and(|slash| slash.trim_start_matches('/').eq_ignore_ascii_case(name))
    }
}

const fn always(_context: &ActionContext) -> bool {
    true
}
const fn needs_thread(context: &ActionContext) -> bool {
    context.has_thread
}
const fn needs_working(context: &ActionContext) -> bool {
    context.has_thread && context.thread_working
}
const fn needs_question(context: &ActionContext) -> bool {
    context.has_thread && context.has_question
}
const fn needs_archived(context: &ActionContext) -> bool {
    context.has_thread && context.thread_archived
}
const fn needs_unarchived(context: &ActionContext) -> bool {
    context.has_thread && !context.thread_archived
}
const fn needs_attachments(context: &ActionContext) -> bool {
    context.has_attachments
}
const fn needs_tabs(context: &ActionContext) -> bool {
    context.has_tabs
}
const fn needs_active_tab(context: &ActionContext) -> bool {
    context.has_active_tab
}
const fn needs_multiple_tabs(context: &ActionContext) -> bool {
    context.multiple_tabs
}

#[expect(
    clippy::too_many_arguments,
    reason = "one static table row spells out every metadata field explicitly"
)]
const fn spec(
    action: Action,
    title: &'static str,
    category: ActionCategory,
    description: &'static str,
    slash: Option<&'static str>,
    available: fn(&ActionContext) -> bool,
) -> ActionSpec {
    ActionSpec {
        action,
        title,
        category,
        description,
        slash,
        available,
    }
}

/// Every action's static metadata, in palette and help order.
pub const ACTIONS: &[ActionSpec] = &[
    spec(
        Action::NewThread,
        "New thread",
        ActionCategory::Workspace,
        "Start a new thread",
        Some("/new"),
        always,
    ),
    spec(
        Action::SubmitPrompt,
        "Send prompt",
        ActionCategory::Workspace,
        "Send the composer prompt, steering a running turn",
        None,
        always,
    ),
    spec(
        Action::FocusSidebar,
        "Focus sidebar",
        ActionCategory::Workspace,
        "Move focus to the workspace sidebar",
        None,
        always,
    ),
    spec(
        Action::FocusTimeline,
        "Focus timeline",
        ActionCategory::Workspace,
        "Move focus to the transcript timeline",
        None,
        always,
    ),
    spec(
        Action::FocusComposer,
        "Focus composer",
        ActionCategory::Workspace,
        "Move focus to the prompt composer",
        None,
        always,
    ),
    spec(
        Action::EditInEditor,
        "Edit in editor",
        ActionCategory::Workspace,
        "Edit the composer in $VISUAL or $EDITOR",
        None,
        always,
    ),
    spec(
        Action::Quit,
        "Quit",
        ActionCategory::Workspace,
        "Quit the client",
        None,
        always,
    ),
    spec(
        Action::StopTurn,
        "Stop response",
        ActionCategory::Thread,
        "Stop the running turn",
        None,
        needs_working,
    ),
    spec(
        Action::Interrupt,
        "Interrupt",
        ActionCategory::Thread,
        "Stop a running turn or quit when idle",
        None,
        always,
    ),
    spec(
        Action::LoadOlder,
        "Load older entries",
        ActionCategory::Thread,
        "Load the next older page of transcript entries",
        None,
        needs_thread,
    ),
    spec(
        Action::ToggleExpanded,
        "Toggle details",
        ActionCategory::Thread,
        "Expand or collapse the focused tool or thought block",
        None,
        needs_thread,
    ),
    spec(
        Action::RenameThread,
        "Rename thread",
        ActionCategory::Thread,
        "Rename the active thread",
        None,
        needs_thread,
    ),
    spec(
        Action::ArchiveThread,
        "Archive thread",
        ActionCategory::Thread,
        "Archive the active thread",
        None,
        needs_unarchived,
    ),
    spec(
        Action::UnarchiveThread,
        "Unarchive thread",
        ActionCategory::Thread,
        "Restore the active thread to the active list",
        None,
        needs_archived,
    ),
    spec(
        Action::ToggleUnread,
        "Toggle unread",
        ActionCategory::Thread,
        "Mark the active thread read or unread",
        None,
        needs_thread,
    ),
    spec(
        Action::DeleteThread,
        "Delete thread",
        ActionCategory::Thread,
        "Delete the active thread",
        None,
        needs_thread,
    ),
    spec(
        Action::ForkThread,
        "Fork thread",
        ActionCategory::Thread,
        "Fork the active thread into a new thread",
        None,
        needs_thread,
    ),
    spec(
        Action::AnswerQuestion,
        "Answer question",
        ActionCategory::Thread,
        "Submit the pending form answer",
        None,
        needs_question,
    ),
    spec(
        Action::DeclineQuestion,
        "Decline question",
        ActionCategory::Thread,
        "Decline or cancel the pending form",
        None,
        needs_question,
    ),
    spec(
        Action::CloseTab,
        "Close tab",
        ActionCategory::Tab,
        "Close the active tab",
        None,
        needs_active_tab,
    ),
    spec(
        Action::CloseOtherTabs,
        "Close other tabs",
        ActionCategory::Tab,
        "Close every tab except the active one",
        None,
        needs_multiple_tabs,
    ),
    spec(
        Action::NextTab,
        "Next tab",
        ActionCategory::Tab,
        "Focus the next open tab",
        None,
        needs_tabs,
    ),
    spec(
        Action::PrevTab,
        "Previous tab",
        ActionCategory::Tab,
        "Focus the previous open tab",
        None,
        needs_tabs,
    ),
    spec(
        Action::ToggleSidebar,
        "Toggle sidebar",
        ActionCategory::Panel,
        "Show or hide the workspace sidebar",
        None,
        always,
    ),
    spec(
        Action::ToggleContextPanel,
        "Toggle context panel",
        ActionCategory::Panel,
        "Show or hide the thread context panel",
        None,
        always,
    ),
    spec(
        Action::OpenModelPicker,
        "Choose model",
        ActionCategory::Picker,
        "Choose the harness and model",
        Some("/model"),
        always,
    ),
    spec(
        Action::OpenThinkingPicker,
        "Choose thinking level",
        ActionCategory::Picker,
        "Choose the thinking level",
        Some("/thinking"),
        always,
    ),
    spec(
        Action::OpenHarnessPicker,
        "Choose harness",
        ActionCategory::Picker,
        "Choose the harness for this thread",
        None,
        always,
    ),
    spec(
        Action::OpenOptionsPicker,
        "Custom options",
        ActionCategory::Picker,
        "Configure harness-specific options",
        None,
        always,
    ),
    spec(
        Action::RefreshCatalog,
        "Refresh catalog",
        ActionCategory::Picker,
        "Re-probe configured harnesses",
        None,
        always,
    ),
    spec(
        Action::OpenWorktreePicker,
        "Switch worktree",
        ActionCategory::Picker,
        "Switch to a thread's worktree or create a worktree for a new thread",
        None,
        needs_thread,
    ),
    spec(
        Action::OpenUsage,
        "Usage limits",
        ActionCategory::Picker,
        "Show subscription usage limits",
        None,
        always,
    ),
    spec(
        Action::SearchThreads,
        "Search transcripts",
        ActionCategory::Picker,
        "Search every thread's transcript",
        None,
        always,
    ),
    spec(
        Action::AttachFile,
        "Attach file",
        ActionCategory::Picker,
        "Attach a local file to the next prompt",
        Some("/attach"),
        always,
    ),
    spec(
        Action::DetachFile,
        "Remove attachment",
        ActionCategory::Picker,
        "Remove a pending attachment",
        Some("/detach"),
        needs_attachments,
    ),
    spec(
        Action::OpenCommandPalette,
        "Command palette",
        ActionCategory::Palette,
        "Search and run any action",
        None,
        always,
    ),
    spec(
        Action::OpenHelp,
        "Help",
        ActionCategory::Help,
        "Open searchable keybindings and actions",
        None,
        always,
    ),
    spec(
        Action::OpenKeybindings,
        "Keybindings",
        ActionCategory::Help,
        "Show the keyboard shortcut reference",
        None,
        always,
    ),
];

impl Action {
    /// This action's row in [`ACTIONS`].
    ///
    /// # Panics
    /// Never: [`ACTIONS`] contains one row for every action variant (tested).
    #[must_use]
    pub fn spec(self) -> &'static ActionSpec {
        ACTIONS
            .iter()
            .find(|spec| spec.action == self)
            .expect("every Action has a static ActionSpec")
    }

    /// The action with slash alias `name`, if any.
    #[must_use]
    pub fn for_slash(name: &str) -> Option<Self> {
        let name = name.strip_prefix('/').unwrap_or(name);
        ACTIONS
            .iter()
            .find(|spec| spec.named(name))
            .map(|spec| spec.action)
    }
}

/// Looks up the action whose slash alias matches `name`.
#[must_use]
pub fn by_slash(name: &str) -> Option<Action> {
    Action::for_slash(name)
}
