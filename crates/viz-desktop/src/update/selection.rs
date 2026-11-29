//! Pure transitions for selection, thread navigation, local drafts, and
//! environment switching.

use viz_client::protocol::{ThreadId, TriageAction, WorktreeTarget};

use crate::{
    effects::{EditSync, EditTarget, Effect, ServerEffect, ThreadChange},
    model::{Model, NewThread, PaneSwitch, Status, apply_optimistic_triage},
};

/// Messages governing the active thread, draft, checkout target, and
/// environment.
#[derive(Debug)]
pub enum SelectionMsg {
    /// Open `thread`, recording the previous selection in back history.
    Select(ThreadId),
    /// Navigate to the previous thread in history.
    GoBack,
    /// Navigate forward in history.
    GoForward,
    /// Set or clear the active draft's project path.
    ChooseDraftProject(Option<String>),
    /// Switch cleanly to a projectless draft while preserving typed composer
    /// text, pills, and attachments.
    StartWithoutProject,
    /// Set the active draft's Git worktree target.
    ChooseDraftWorktree(WorktreeTarget),
    /// Toggle `Start from remote` for a draft's `New worktree` base ref.
    ToggleDraftRemoteBase,
    /// Pick a branch or base ref for the active draft from the Home context
    /// strip.
    ChooseDraftBranch {
        /// Selected branch name.
        name: String,
        /// Optional tracked upstream ref.
        upstream: Option<String>,
    },
    /// Move an idle thread to another Git worktree.
    MoveThread {
        /// Thread id.
        thread: ThreadId,
        /// Target checkout.
        worktree: WorktreeTarget,
    },
    /// Switch to another environment and optionally open `thread` there.
    OpenInEnvironment {
        /// Target environment id.
        environment: String,
        /// Optional thread to select after connecting.
        thread: Option<ThreadId>,
    },
    /// Retry connecting to the server immediately.
    Reconnect,
}

pub(super) fn update(model: &mut Model, msg: SelectionMsg) -> Vec<Effect> {
    let mut effects = Vec::new();
    match msg {
        SelectionMsg::Select(thread) => select_thread(model, thread, &mut effects),
        SelectionMsg::GoBack => travel(model, true, &mut effects),
        SelectionMsg::GoForward => travel(model, false, &mut effects),
        SelectionMsg::ChooseDraftProject(path) => {
            choose_draft_project(model, path.as_deref(), &mut effects);
        }
        SelectionMsg::StartWithoutProject => start_without_project(model, &mut effects),
        SelectionMsg::ChooseDraftWorktree(target) => {
            model.composer.open_picker = None;
            if let Some(draft) = model.ensure_editable_launch() {
                draft.worktree = (target != WorktreeTarget::Local).then_some(target);
            }
            effects.push(focus_draft());
        }
        SelectionMsg::ToggleDraftRemoteBase => toggle_draft_remote_base(model, &mut effects),
        SelectionMsg::ChooseDraftBranch { name, upstream } => {
            choose_draft_branch(model, name, upstream.as_deref(), &mut effects);
        }
        SelectionMsg::MoveThread { thread, worktree } => {
            model.composer.open_picker = None;
            effects.push(Effect::Server(ServerEffect::Move { thread, worktree }));
        }
        SelectionMsg::OpenInEnvironment {
            environment,
            thread,
        } => open_in_environment(model, environment, thread, &mut effects),
        SelectionMsg::Reconnect => {
            model.connection.status = Status::Connecting;
            effects.push(Effect::Server(ServerEffect::Reconnect));
        }
    }
    effects
}

pub(super) const fn focus_draft() -> Effect {
    Effect::Focus {
        key: "draft",
        select_all: false,
        when_shown: false,
    }
}

fn choose_draft_project(model: &mut Model, path: Option<&str>, effects: &mut Vec<Effect>) {
    model.composer.open_picker = None;
    model.composer.home_project.query.clear();
    model.composer.home_project.highlighted = 0;
    effects.push(Effect::SyncEdit(EditSync::Clear(
        EditTarget::HomeProjectQuery,
    )));
    let project = path.and_then(|p| model.cache().project(p)).cloned();
    if let Some(thread) = model.editable_launch() {
        thread.set_project(project.as_ref());
    } else if model.selection.selected().is_none() && model.connected() {
        cancel_watch(model, effects);
        let draft = NewThread::new(project.as_ref());
        model.selection.target = crate::model::state::ActiveTarget::Draft(Box::new(draft));
    }
    if let Some(project) = project.filter(|project| project.git) {
        super::load_checkouts(model, project.path, effects);
    }
    effects.push(focus_draft());
}

fn start_without_project(model: &mut Model, effects: &mut Vec<Effect>) {
    model.composer.open_picker = None;
    model.composer.home_project.query.clear();
    model.composer.home_project.highlighted = 0;
    effects.push(Effect::SyncEdit(EditSync::Clear(
        EditTarget::HomeProjectQuery,
    )));
    if let Some(thread) = model.editable_launch() {
        thread.set_project(None);
    } else if model.connected() {
        let draft = NewThread::new(None);
        prepare_draft(model, draft, effects);
        return;
    }
    effects.push(focus_draft());
}

fn toggle_draft_remote_base(model: &mut Model, effects: &mut Vec<Effect>) {
    let project_path = model
        .selection
        .new_thread()
        .and_then(|draft| draft.project.clone());
    let project_branch = project_path
        .as_deref()
        .and_then(|path| model.cache().project(path))
        .and_then(|project| project.branch.clone());
    let branches = project_path
        .as_deref()
        .and_then(|path| model.checkouts(path))
        .map(|checkouts| checkouts.branches.clone())
        .unwrap_or_default();
    let Some(draft) = model.editable_launch() else {
        return;
    };
    let want_remote = !draft.remote_base;
    if let Some(WorktreeTarget::New { base, .. }) = &mut draft.worktree
        && let Some(current) = base.clone().or(project_branch)
    {
        if want_remote {
            let Some(remote) =
                crate::model::git::remote_branch_counterpart(&current, None, &branches)
            else {
                draft.remote_base = false;
                effects.push(Effect::Toast {
                    title: format!("No remote branch for {current}"),
                    detail: Some("Choose a branch with a remote tracking ref.".into()),
                    tone: crate::ui::Tone::Neutral,
                });
                return;
            };
            draft.remote_base = true;
            *base = Some(remote);
        } else {
            draft.remote_base = false;
            *base = Some(crate::model::git::local_branch_counterpart(
                &current, &branches,
            ));
        }
    } else {
        draft.remote_base = want_remote;
    }
}

fn choose_draft_branch(
    model: &mut Model,
    name: String,
    upstream: Option<&str>,
    effects: &mut Vec<Effect>,
) {
    model.composer.open_picker = None;
    model.composer.draft_branch.query.clear();
    model.composer.draft_branch.highlighted = 0;
    effects.push(Effect::SyncEdit(EditSync::Clear(
        EditTarget::DraftBranchQuery,
    )));
    let branches = model
        .selection
        .new_thread()
        .and_then(|draft| draft.project.as_deref())
        .and_then(|path| model.checkouts(path))
        .map(|checkouts| checkouts.branches.clone())
        .unwrap_or_default();
    if let Some(draft) = model.editable_launch() {
        let base = if draft.remote_base {
            if let Some(remote) =
                crate::model::git::remote_branch_counterpart(&name, upstream, &branches)
            {
                remote
            } else {
                draft.remote_base = false;
                effects.push(Effect::Toast {
                    title: format!("No remote branch for {name}"),
                    detail: Some("Using the local branch as the base.".into()),
                    tone: crate::ui::Tone::Neutral,
                });
                name
            }
        } else {
            name
        };
        draft.worktree = Some(WorktreeTarget::New {
            base: Some(base),
            branch: None,
        });
    }
    effects.push(focus_draft());
}

pub(super) fn select_thread(model: &mut Model, thread: ThreadId, effects: &mut Vec<Effect>) {
    if let Some(current) = model
        .selection
        .selected()
        .filter(|current| *current != thread)
    {
        model.selection.back.push(current);
        model.selection.forward.clear();
    }
    open_thread(model, thread, effects);
}

/// Opens the previous (`back`) or next live thread in navigation history.
///
/// The thread being left is the pending watch target while one loads, not
/// the still-visible previous thread: pressing Back mid-load pushed the
/// thread on screen onto the forward stack and lost the one being opened.
fn travel(model: &mut Model, back: bool, effects: &mut Vec<Effect>) {
    let mut next = None;
    loop {
        let candidate = if back {
            model.selection.back.pop()
        } else {
            model.selection.forward.pop()
        };
        let Some(candidate) = candidate else {
            break;
        };
        if model.summary(candidate).is_some() {
            next = Some(candidate);
            break;
        }
    }
    let Some(next) = next else {
        return;
    };
    let current = model
        .selection
        .watch
        .requested()
        .map(|watch| watch.thread)
        .or_else(|| model.selection.selected())
        .filter(|current| *current != next);
    if let Some(current) = current {
        if back {
            model.selection.forward.push(current);
        } else {
            model.selection.back.push(current);
        }
    }
    open_thread(model, next, effects);
}

pub(super) fn open_thread(model: &mut Model, thread: ThreadId, effects: &mut Vec<Effect>) {
    model.git.popup = None;
    request_watch(model, thread, effects);
    effects.push(focus_draft());
    if model.connected()
        && model
            .summary(thread)
            .is_some_and(|summary| summary.lifecycle.unread)
    {
        apply_thread_change(
            model,
            thread,
            ThreadChange::Triage(TriageAction::MarkRead),
            model.disclosure.tool_clock,
            effects,
        );
    }
}

pub(super) fn request_watch(model: &mut Model, thread: ThreadId, effects: &mut Vec<Effect>) {
    if model.selection.watch.requested().map_or_else(
        || {
            model
                .selection
                .watch
                .live()
                .is_some_and(|watch| watch.thread == thread)
        },
        |watch| watch.thread == thread,
    ) {
        return;
    }
    model.selection.fork_request = None;
    model.selection.fork_prompt = None;
    let generation = model.ticket();
    if model.connected() {
        model
            .selection
            .watch
            .begin(crate::model::state::ThreadWatch { thread, generation });
    } else {
        show_thread(model, thread, false, effects);
    }
    effects.push(Effect::Server(ServerEffect::Select(thread, generation)));
}

/// Switches visible selection to `thread`, swapping saved drafts and setting
/// loading state until its transcript view arrives. Pass `cut = true` for
/// initial connection restore so startup lands without a switch transition.
pub(super) fn show_thread(
    model: &mut Model,
    thread: ThreadId,
    cut: bool,
    effects: &mut Vec<Effect>,
) {
    if model.selection.selected() == Some(thread) {
        return;
    }
    model.selection.switch = if cut {
        PaneSwitch::Cut
    } else if model.selection.new_thread().is_some() || crate::home::is_active(model) {
        PaneSwitch::Fade
    } else {
        model
            .selection
            .selected()
            .map_or(PaneSwitch::Cut, |from| model.switch_direction(from, thread))
    };
    if model.selection.switch != PaneSwitch::Cut {
        effects.push(Effect::Animate);
    }
    super::drafts::leave(model, effects);
    if model
        .palette
        .message_jump
        .is_some_and(|(target, _)| target != thread)
    {
        model.palette.message_jump = None;
    }
    model.selection.target = crate::model::state::ActiveTarget::Thread(thread);
    let restored = model.cache_mut().drafts.remove(&thread).unwrap_or_default();
    let text = restored.text.clone();
    let pills = restored.pills.clone();
    model.composer.draft = restored;
    super::drafts::entered(model);
    reset_active_view(model);
    if model.cache().open_thread(thread).is_none() {
        model.cache_mut().open_thread_mut(thread).loading = true;
    } else if let Some(open) = model.cache_mut().open_thread_existing_mut(thread) {
        open.media_slots.clear();
    }
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text,
        pills,
    }));
}

pub(super) fn cancel_watch(model: &mut Model, effects: &mut Vec<Effect>) {
    model.selection.fork_request = None;
    model.selection.fork_prompt = None;
    model.selection.watch = crate::model::state::WatchPhase::Closed;
    effects.push(Effect::Server(ServerEffect::ClearSelection));
}

pub(super) fn clear_selection(model: &mut Model, effects: &mut Vec<Effect>) {
    model.selection.fork_request = None;
    model.selection.fork_prompt = None;
    model.selection.watch = crate::model::state::WatchPhase::Closed;
    let had_text = !model.composer.draft.text.is_empty() || model.composer.editing_queued.is_some();
    super::drafts::leave(model, effects);
    reset_active_view(model);
    if had_text {
        effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::Draft)));
    }
}

pub(super) fn reset_active_view(model: &mut Model) {
    model.timeline.reset_viewport();
    model.composer.completion.reset();
    model.composer.open_picker = None;
    model.composer.drag_over = false;
    model.composer.lightbox = None;
    model.composer.history_cursor = None;
    model.composer.history_stash = None;
    model.composer.editing_queued = None;
    model.composer.queued_expanded = false;
}

pub(super) fn prepare_draft(model: &mut Model, thread: NewThread, effects: &mut Vec<Effect>) {
    if !model.connected() {
        return;
    }
    super::load_harnesses(model, effects);
    model.selection.switch = PaneSwitch::Fade;
    clear_selection(model, effects);
    effects.push(Effect::Server(ServerEffect::ClearSelection));
    model.selection.target = crate::model::state::ActiveTarget::Draft(Box::new(thread));
    effects.push(focus_draft());
}

pub(super) fn open_in_environment(
    model: &mut Model,
    environment: String,
    thread: Option<ThreadId>,
    effects: &mut Vec<Effect>,
) {
    model.sidebar.env_menu = false;
    if model.connection.environment.as_deref() == Some(environment.as_str()) {
        if let Some(thread) = thread {
            select_thread(model, thread, effects);
        }
        return;
    }
    super::server_sync::recover_submissions(model, effects);
    super::drafts::leave(model, effects);
    model.connection.reset_session(crate::model::SessionId(0));
    model.connection.status = Status::Connecting;
    model.connection.environment = Some(environment.clone());
    model.connection.epoch = model.connection.epoch.wrapping_add(1);
    model.selection.switch = PaneSwitch::Cut;
    model.selection.watch = crate::model::state::WatchPhase::Closed;
    model.selection.back.clear();
    model.selection.forward.clear();
    model.cache_mut().edits.clear();
    model.cache_mut().clear_server_data();
    model.timeline.file_preview = None;
    model.sidebar.dismiss_overlays();
    model.palette = crate::model::PaletteState::default();
    reset_active_view(model);
    effects.push(Effect::ClearPreviewImage);
    effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::Draft)));
    effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::PaletteQuery)));
    effects.push(Effect::Server(ServerEffect::Environment {
        environment,
        thread,
    }));
}

/// Applies a thread metadata/triage change optimistically to the cache,
/// exposing the local edit until a server update or matching reply and emitting
/// the corresponding server RPC.
pub(super) fn apply_thread_change(
    model: &mut Model,
    thread: ThreadId,
    change: ThreadChange,
    now_ms: i64,
    effects: &mut Vec<Effect>,
) {
    let op_id = model.summary(thread).cloned().map(|mut summary| {
        match &change {
            ThreadChange::Title(title) => summary.title.clone_from(title),
            ThreadChange::Triage(action) => apply_optimistic_triage(&mut summary, action, now_ms),
            ThreadChange::Project(project) => summary.project.clone_from(project),
        }
        let ticket = model.ticket();
        model
            .cache_mut()
            .edits
            .threads
            .insert(thread, viz_client::core::PendingEdit::new(ticket, summary));
        ticket
    });
    effects.push(Effect::Server(ServerEffect::Update {
        op_id,
        thread,
        change,
    }));
}
