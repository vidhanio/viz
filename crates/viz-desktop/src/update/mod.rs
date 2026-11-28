//! Pure state transitions: `fn update(&mut Model, Msg) -> Vec<Effect>`,
//! grouped per feature.
//!
//! Nothing under `update` imports Rune, Tokio, channels, or performs I/O.

mod composer;
mod composer_actions;
mod drafts;
mod git;
pub use git::{GIT_BRANCH_SEARCH, GitMsg};
mod home;
pub mod model_picker;
mod model_picker_keys;
mod palette;
mod projects;
pub mod requests;
mod selection;
mod server;
mod server_msg;
mod server_sync;
mod shell;
mod sidebar;
mod sidebar_triage;
mod timeline;

pub use self::{
    composer::{
        COMPLETION_LIST, ComposerMsg, DRAFT_BRANCH_LIST, DRAFT_BRANCH_SEARCH, HOME_PROJECT_LIST,
        HOME_PROJECT_SEARCH,
    },
    model_picker::ModelPickerMsg,
    model_picker_keys::PickerKey,
    palette::PaletteMsg,
    selection::SelectionMsg,
    server::ServerMsg,
    shell::ShellMsg,
    sidebar::{INLINE_RENAME_INPUT, PROJECT_FILTER_INPUT, PROJECT_FILTER_LIST, SidebarMsg},
    timeline::TimelineMsg,
};
use crate::{effects::Effect, model::Model};

/// Keyboard navigation key translated at the view boundary so `update` stays
/// independent of Rune input types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    /// Move highlight up.
    Up,
    /// Move highlight down.
    Down,
    /// Step selection left (e.g., model thinking levels).
    Left,
    /// Step selection right (e.g., model thinking levels).
    Right,
    /// Activate highlighted choice.
    Enter,
    /// Complete highlighted choice.
    Tab,
    /// Dismiss active menu or completion.
    Escape,
}

/// Top-level message routed through [`update`].
#[derive(Debug)]
pub enum Msg {
    Requests(requests::RequestMsg),
    Git(GitMsg),
    /// Global lifecycle event from the background server or blocking platform
    /// worker (endpoint, connection status, initial handshake, local attach).
    Server(ServerMsg),
    /// Event scoped to a specific server WebSocket session; dropped when the
    /// session has been superseded by a reconnect or environment switch.
    Session {
        /// Session id that produced this message.
        session: crate::model::SessionId,
        /// Payload routed to [`server::update`] when `session` is still active.
        msg: Box<ServerMsg>,
    },
    /// Thread selection, navigation history, draft setup, or environment
    /// switch.
    Selection(SelectionMsg),
    /// Sidebar view mode, filter, menus, dialogs, and thread/project actions.
    Sidebar(SidebarMsg),
    /// Composer text, attachments, completions, and tasks dock.
    Composer(ComposerMsg),
    /// Unified model picker and access-mode popovers.
    ModelPicker(ModelPickerMsg),
    /// Timeline disclosure, pagination, links, and tool clock ticks.
    Timeline(TimelineMsg),
    /// Command palette modal actions.
    Palette(PaletteMsg),
    /// Window focus, geometry, shell slot toggles, preferences, and toasts.
    Shell(ShellMsg),
}

impl Msg {
    pub(crate) const fn uses_draft(&self) -> bool {
        match self {
            Self::Composer(msg) => matches!(
                msg,
                ComposerMsg::DraftChanged
                    | ComposerMsg::SendInput
                    | ComposerMsg::QueueInput
                    | ComposerMsg::StartAttachments(_)
                    | ComposerMsg::RemoveAttachment(_)
                    | ComposerMsg::InsertAttachmentRef(_)
                    | ComposerMsg::HistoryStep { .. }
                    | ComposerMsg::EditQueued(_)
                    | ComposerMsg::CancelEditQueued
                    | ComposerMsg::RemoveQueued(_)
                    | ComposerMsg::PollCompletion { .. }
                    | ComposerMsg::CompletionKey { .. }
                    | ComposerMsg::ChooseCompletion { .. }
                    | ComposerMsg::ChooseCompletionThinking { .. }
                    | ComposerMsg::HomeProjectKey(_)
                    | ComposerMsg::DraftBranchKey(_)
            ),
            Self::Selection(msg) => !matches!(
                msg,
                SelectionMsg::MoveThread { .. } | SelectionMsg::Reconnect
            ),
            Self::Sidebar(msg) => matches!(
                msg,
                SidebarMsg::NewThread
                    | SidebarMsg::NewThreadIn { .. }
                    | SidebarMsg::OpenDraft(_)
                    | SidebarMsg::DiscardDraft(_)
                    | SidebarMsg::JumpToIndex { .. }
            ),
            Self::Palette(msg) => matches!(
                msg,
                PaletteMsg::Key { .. } | PaletteMsg::Choose(_) | PaletteMsg::Project(_)
            ),
            Self::ModelPicker(msg) => matches!(
                msg,
                ModelPickerMsg::Choose(_)
                    | ModelPickerMsg::ChooseLevel { .. }
                    | ModelPickerMsg::SetOption { .. }
                    | ModelPickerMsg::SetFast(_)
                    | ModelPickerMsg::Key(_)
                    | ModelPickerMsg::ChooseAccess(_)
            ),
            Self::Timeline(msg) => matches!(
                msg,
                TimelineMsg::OpenThreadLink { .. }
                    | TimelineMsg::OpenUrl(_)
                    | TimelineMsg::ReplyTo(_)
            ),
            Self::Git(_) | Self::Requests(_) | Self::Shell(_) => false,
            Self::Server(msg) => msg.uses_draft(),
            Self::Session { msg, .. } => msg.uses_draft(),
        }
    }
}

impl ServerMsg {
    const fn uses_draft(&self) -> bool {
        matches!(
            self,
            Self::StatusChanged(_)
                | Self::Connected { .. }
                | Self::WorkspaceSynced { .. }
                | Self::WorkspaceDelta { .. }
                | Self::ThreadView { reset: true, .. }
                | Self::SubmissionFinished { .. }
                | Self::ThreadForked { .. }
                | Self::ProjectPalette { .. }
                | Self::SelectFailed { .. }
        )
    }
}

/// Pure reducer applying `msg` to `model` and returning side effects to run at
/// the shell edge.
#[must_use]
pub fn update(
    model: &mut Model,
    msg: Msg,
    snapshot: Option<crate::model::composer_state::DraftSnapshot>,
) -> Vec<Effect> {
    if matches!(&msg, Msg::Session { session, .. } if *session != model.connection.live.id) {
        return Vec::new();
    }
    let has_snapshot = snapshot.is_some();
    if let Some(snapshot) = snapshot {
        model.composer.draft.text = snapshot.text;
        model.composer.draft.pills = snapshot.pills;
    }
    let mut effects = match msg {
        Msg::Requests(msg) => requests::update(model, msg),
        Msg::Git(msg) => git::update(model, msg),
        Msg::Server(msg) => server::update(model, msg),
        Msg::Session { msg, .. } => server::update(model, *msg),
        Msg::Selection(msg) => selection::update(model, msg),
        Msg::Sidebar(msg) => sidebar::update(model, msg),
        Msg::Composer(msg) => composer::update(model, msg),
        Msg::ModelPicker(msg) => model_picker::update(model, msg),
        Msg::Timeline(msg) => timeline::update(model, msg),
        Msg::Palette(msg) => palette::update(model, msg),
        Msg::Shell(msg) => shell::update(model, msg),
    };
    composer_actions::reconcile_completion_scope(model);
    git::reconcile(model, &mut effects);
    requests::reconcile(model);
    if has_snapshot {
        drafts::sync(model, &mut effects);
        model.composer.draft.text = String::new();
        model.composer.draft.pills = Vec::new();
    }
    effects
}

fn load_checkouts(model: &mut Model, project: String, effects: &mut Vec<Effect>) {
    let ticket = model.ticket();
    model
        .cache_mut()
        .insert_checkout(project.clone(), crate::model::AsyncSlot::Loading(ticket));
    effects.push(Effect::Server(
        crate::effects::ServerEffect::LoadCheckouts { project, ticket },
    ));
}

fn load_harnesses(model: &mut Model, effects: &mut Vec<Effect>) {
    let ticket = model.ticket();
    model.connection.live.harness_request = Some(ticket);
    effects.push(Effect::Server(crate::effects::ServerEffect::LoadHarnesses(
        ticket,
    )));
}
