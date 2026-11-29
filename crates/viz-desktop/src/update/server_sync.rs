//! Pure helper transitions for workspace sync, thread view updates, failed
//! send recovery, attachment ingestion, and optimistic rollback.

use viz_client::protocol::{
    Entry, EntryAnchor, EntryId, EntryPage, Project, Task, ThreadId, ThreadState, ThreadStatus,
    ThreadSummary, WorkspaceChange,
};

use super::selection::{clear_selection, focus_draft, request_watch, select_thread, show_thread};
use crate::{
    effects::{EditSync, Effect, LoadedAttachments, ServerEffect},
    model::{
        AttachmentTarget, DraftData, Model, PaneSwitch, Transcript,
        requests::pending_ids,
        submission::{PendingSubmission, SubmissionKey, SubmissionOutcome, SubmissionTarget},
        thread_title,
    },
};

pub(super) fn is_active_env(model: &Model, env: &str) -> bool {
    model
        .connection
        .environment
        .as_deref()
        .is_none_or(|active| active == env)
}

pub(super) fn apply_workspace_sync(
    model: &mut Model,
    rev: u64,
    projects: Vec<Project>,
    threads: Vec<ThreadSummary>,
    tasks: Vec<Task>,
    effects: &mut Vec<Effect>,
) {
    for thread in &threads {
        maybe_notify_thread_finished(model, thread, effects);
    }
    let fallback = model
        .selection
        .selected()
        .and_then(|id| model.summary(id))
        .filter(|thread| !threads.iter().any(|current| current.id == thread.id))
        .and_then(|old| {
            let mut ancestor = old.parent.filter(|_| {
                old.parent_environment
                    .as_ref()
                    .is_none_or(|env| Some(env) == model.connection.environment.as_ref())
            });
            while let Some(id) = ancestor {
                if threads.iter().any(|current| current.id == id) {
                    return Some(id);
                }
                ancestor = model.summary(id).and_then(|parent| parent.parent);
            }
            None
        });
    let cache = model.cache_mut();
    cache.rev = rev;
    cache.edits.advance(rev);
    cache.set_projects(projects);
    cache.set_threads(threads);
    cache.tasks = tasks;
    if model.connected()
        && model.selection.new_thread().is_none()
        && model
            .selection
            .selected()
            .is_some_and(|id| model.summary(id).is_none())
    {
        if let Some(id) = fallback {
            select_thread(model, id, effects);
        } else {
            clear_selection(model, effects);
            effects.push(Effect::Server(ServerEffect::ClearSelection));
        }
    }
}

/// Applies incremental revisioned entity changes without full workspace list
/// reloads, retiring superseded optimistic edits against `rev`.
pub(super) fn apply_workspace_delta(
    model: &mut Model,
    rev: u64,
    changes: Vec<WorkspaceChange>,
    effects: &mut Vec<Effect>,
) {
    model
        .cache_mut()
        .draft_writes
        .retain(|_, write| write.protects(rev));
    let mut selected_removed = false;
    let mut fallback = None;
    for change in changes {
        match change {
            WorkspaceChange::ThreadUpsert { thread } => {
                let thread = *thread;
                maybe_notify_thread_finished(model, &thread, effects);
                model.cache_mut().upsert_thread(thread);
            }
            WorkspaceChange::ThreadRemoved { thread } => {
                if model.selection.selected() == Some(thread) {
                    selected_removed = true;
                    fallback = ancestor_fallback(model, thread);
                }
                model.cache_mut().remove_thread(thread);
                model.cache_mut().drafts.remove(&thread);
                model.cache_mut().edits.threads.remove(&thread);
            }
            WorkspaceChange::ProjectUpsert { project } => {
                let project = *project;
                model.cache_mut().upsert_project(project);
            }
            WorkspaceChange::ProjectRemoved { project } => {
                model.cache_mut().remove_project(&project);
                model.cache_mut().edits.projects.remove(&project);
            }
            WorkspaceChange::DraftUpsert { draft } => model.upsert_draft(*draft, rev),
            WorkspaceChange::DraftRemoved { draft } => model.remove_draft(draft, rev),
            WorkspaceChange::TaskUpsert { task } => {
                model.cache_mut().upsert_task(*task);
            }
            WorkspaceChange::TaskRemoved { task } => {
                model.cache_mut().remove_task(task);
            }
            WorkspaceChange::Resync => {}
        }
    }
    let cache = model.cache_mut();
    cache.rev = cache.rev.max(rev);
    cache.edits.advance(rev);
    if selected_removed
        && model.connected()
        && model.selection.new_thread().is_none()
        && model
            .selection
            .selected()
            .is_some_and(|id| model.summary(id).is_none())
    {
        if let Some(id) = fallback.filter(|id| model.summary(*id).is_some()) {
            select_thread(model, id, effects);
        } else {
            model.selection.switch = PaneSwitch::Fade;
            clear_selection(model, effects);
            effects.push(Effect::Animate);
            effects.push(Effect::Server(ServerEffect::ClearSelection));
        }
    }
}

fn maybe_notify_thread_finished(model: &Model, thread: &ThreadSummary, effects: &mut Vec<Effect>) {
    use ThreadStatus::{Failed, Idle, Working};

    let Some(before) = model.summary(thread.id).map(|old| old.status) else {
        return;
    };
    let ran = before == Working;
    let watched = model.disclosure.focused && model.selection.selected() == Some(thread.id);
    let body = match thread.status {
        _ if before == thread.status || watched => return,
        _ if thread.parent.is_some() => return,
        Idle if ran => "Finished",
        Failed if ran => "Failed",
        _ => return,
    };
    effects.push(Effect::Notify {
        thread: thread.id,
        title: thread_title(thread).to_owned(),
        body,
    });
}

fn ancestor_fallback(model: &Model, removed: ThreadId) -> Option<ThreadId> {
    let old = model.summary(removed)?;
    let mut ancestor = old.parent.filter(|_| {
        old.parent_environment
            .as_ref()
            .is_none_or(|env| Some(env) == model.connection.environment.as_ref())
    });
    while let Some(id) = ancestor {
        if id != removed && model.summary(id).is_some() {
            return Some(id);
        }
        ancestor = model.summary(id).and_then(|parent| parent.parent);
    }
    None
}

pub(super) fn apply_thread_state(
    model: &mut Model,
    thread: ThreadId,
    mut state: ThreadState,
    effects: &mut Vec<Effect>,
) {
    let live = state.live.take();
    let active = model.selection.selected() == Some(thread);
    let gone: Vec<_> = model
        .cache()
        .open_thread(thread)
        .and_then(|open| open.state.as_ref())
        .map(|prior| {
            pending_ids(&prior.requests)
                .filter(|id| !pending_ids(&state.requests).any(|current| current == *id))
                .collect()
        })
        .unwrap_or_default();
    if active {
        rescue_unsent_answers(model, &gone, effects);
    }
    model.requests.forget(&gone);
    let open = model.cache_mut().open_thread_mut(thread);
    let deck_changed = active
        && open
            .state
            .as_ref()
            .is_some_and(|prior| prior.requests != state.requests || prior.queue != state.queue);
    open.transcript.sync_acp(live.as_ref());
    open.state = Some(state);
    if deck_changed {
        effects.push(Effect::Animate);
    }
}

/// Moves text typed into question forms that closed without an answer
/// (`gone`, cancelled by the harness or the run) into the empty composer.
///
/// The form and its text vanished with the request, losing a long answer
/// the user had not sent yet. A composer that already holds a draft is left
/// alone rather than overwritten.
fn rescue_unsent_answers(
    model: &mut Model,
    gone: &[viz_client::protocol::HarnessRequestId],
    effects: &mut Vec<Effect>,
) {
    if !model.composer.draft.is_empty() || model.composer.editing_queued.is_some() {
        return;
    }
    let text = gone
        .iter()
        .filter_map(|id| model.requests.unsent_text(*id))
        .collect::<Vec<_>>()
        .join("\n\n");
    if text.is_empty() {
        return;
    }
    model.composer.draft.text.clone_from(&text);
    model.composer.draft_dirty = true;
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text,
        pills: Vec::new(),
    }));
    effects.push(Effect::Toast {
        title: "Question closed".into(),
        detail: Some("Your unsent answer was moved to the composer.".into()),
        tone: crate::ui::Tone::Neutral,
    });
}

pub(super) fn apply_thread_view(
    model: &mut Model,
    thread: ThreadId,
    entries: &[Entry],
    reset: bool,
    before: Option<EntryId>,
    effects: &mut Vec<Effect>,
) {
    if reset {
        model.cache_mut().retain_open_thread(thread);
    }
    let open = model.cache_mut().open_thread_mut(thread);
    if reset {
        let mut transcript = Transcript::from_entries(entries.iter(), before);
        transcript.committed_full_rev = open.transcript.committed_full_rev.wrapping_add(1);
        transcript.live_rev = open.transcript.live_rev.wrapping_add(1);
        open.transcript = transcript;
        open.history = None;
        open.loading = false;
        open.history_request = None;
        open.media_slots.clear();
        model.connection.live.pending_media.clear();
        model.connection.live.queued_media.clear();
        if model.selection.selected() == Some(thread) {
            super::composer_actions::end_history_recall(model);
        }
    } else {
        open.transcript.append(entries.iter());
    }
    if model.selection.selected() == Some(thread) {
        super::palette::continue_message_jump(model, effects);
    }
}

/// Splices a requested history page into the open thread.
///
/// An older page whose cursor equals the anchor it was requested for made no
/// progress; keeping that cursor would leave the top rows visible and re-fire
/// `LoadEarlier` for the same anchor on every scroll frame, so it is treated
/// as the start of history instead.
pub(super) fn apply_history_loaded(
    model: &mut Model,
    thread: ThreadId,
    request: (EntryAnchor, crate::model::Ticket),
    page: Option<EntryPage>,
    effects: &mut Vec<Effect>,
) {
    if model.selection.selected() != Some(thread)
        || model.open_thread().and_then(|open| open.history_request) != Some(request)
    {
        return;
    }
    let open = model.cache_mut().open_thread_mut(thread);
    open.history_request = None;
    let Some(page) = page else {
        effects.push(Effect::Toast {
            title: "Couldn’t load message history".into(),
            detail: None,
            tone: crate::ui::Tone::Danger,
        });
        return;
    };
    match request.0 {
        EntryAnchor::Before { entry } => {
            let transcript = open
                .history
                .as_mut()
                .map_or(&mut open.transcript, |window| &mut window.transcript);
            transcript.prepend(&page);
            if page.before == Some(entry) {
                transcript.before = None;
            }
            if let Some(window) = &open.history
                && window.at_bottom == Some(true)
                && let Some(entry) = window.after
            {
                super::palette::request_history(
                    model,
                    thread,
                    EntryAnchor::After { entry },
                    effects,
                );
            }
        }
        EntryAnchor::Around { entry } => {
            let transcript = Transcript::from_entries(&page.entries, page.before);
            if let Some(target) = crate::model::message_row(&transcript, entry) {
                open.history = Some(crate::model::HistoryWindow {
                    transcript,
                    after: page.after,
                    at_bottom: None,
                });
                model.timeline.far_from_bottom = false;
                model.timeline.bump_fold_rev();
                super::composer_actions::end_history_recall(model);
                super::palette::reveal_message(model, thread, target, effects);
            } else {
                effects.push(Effect::Toast {
                    title: "Message is no longer available".into(),
                    detail: None,
                    tone: crate::ui::Tone::Warning,
                });
            }
        }
        EntryAnchor::After { .. } => {
            if let Some(window) = &mut open.history {
                window.transcript.append(&page.entries);
                window.after = page.after;
                if window.after.is_none() {
                    open.history = None;
                    model.timeline.bump_fold_rev();
                    super::composer_actions::end_history_recall(model);
                    effects.push(Effect::ScrollToBottom(model.timeline_page_key()));
                }
            }
        }
        EntryAnchor::Latest => {}
    }
}

pub(super) fn apply_select_failed(
    model: &mut Model,
    request: crate::model::state::ThreadWatch,
    previous: Option<ThreadId>,
    error: String,
    effects: &mut Vec<Effect>,
) {
    if !model.selection.watch.fail(request) {
        return;
    }
    model.selection.fork_prompt = None;
    match previous {
        Some(thread)
            if model
                .selection
                .watch
                .live()
                .is_some_and(|watch| watch.thread == thread) =>
        {
            show_thread(model, thread, false, effects);
        }
        Some(thread) if thread != request.thread => {
            model.selection.watch = crate::model::state::WatchPhase::Closed;
            request_watch(model, thread, effects);
        }
        _ => {
            if model.selection.selected().is_some() {
                clear_selection(model, effects);
            }
            if previous.is_some() {
                effects.push(Effect::Server(ServerEffect::ClearSelection));
            }
        }
    }
    effects.push(Effect::Toast {
        title: "Request failed".into(),
        detail: Some(error),
        tone: crate::ui::Tone::Danger,
    });
}

pub(super) fn apply_thread_created(
    model: &mut Model,
    draft: viz_client::protocol::DraftId,
    thread: ThreadId,
    effects: &mut Vec<Effect>,
) {
    if model
        .selection
        .new_thread()
        .is_none_or(|pending| pending.id != draft)
    {
        return;
    }
    model.selection.target = crate::model::state::ActiveTarget::Thread(thread);
    model.composer.draft_target = None;
    model.composer.draft_dirty = true;
    super::drafts::sync(model, effects);
    model.selection.switch = PaneSwitch::Cut;
    effects.push(Effect::Animate);
    let open = model.cache_mut().open_thread_mut(thread);
    open.transcript = Transcript::default();
    open.state = None;
    open.loading = true;
    open.history_request = None;
    effects.push(focus_draft());
    request_watch(model, thread, effects);
}

pub(super) fn finish_submission(
    model: &mut Model,
    key: SubmissionKey,
    outcome: SubmissionOutcome,
    effects: &mut Vec<Effect>,
) {
    let Some(mut pending) = model.submissions.remove(&key) else {
        return;
    };
    match outcome {
        SubmissionOutcome::Created(thread) => {
            if let SubmissionTarget::Launch(draft) = pending.target {
                super::drafts::write(model, draft.id, None, effects);
                apply_thread_created(model, draft.id, thread, effects);
            }
        }
        SubmissionOutcome::Sent => {}
        SubmissionOutcome::Rejected(detail) => {
            pending.draft.retry_submission = None;
            restore_submission(model, key.environment, pending, effects);
            effects.push(Effect::Toast {
                title: "Request failed".into(),
                detail: Some(detail),
                tone: crate::ui::Tone::Danger,
            });
        }
        SubmissionOutcome::Unknown => restore_submission(model, key.environment, pending, effects),
    }
}

pub(super) fn recover_submissions(model: &mut Model, effects: &mut Vec<Effect>) {
    for (key, pending) in std::mem::take(&mut model.submissions) {
        restore_submission(model, key.environment, pending, effects);
    }
}

fn restore_submission(
    model: &mut Model,
    environment: String,
    pending: PendingSubmission,
    effects: &mut Vec<Effect>,
) {
    let active = model.active_env_key() == environment;
    match pending.target {
        SubmissionTarget::Launch(thread) => {
            if active
                && model
                    .selection
                    .new_thread()
                    .is_some_and(|open| open.id == thread.id)
            {
                restore_active_draft(model, pending.draft, effects);
            } else {
                if active {
                    let target = viz_client::protocol::DraftTarget::Launch(Box::new(
                        crate::model::drafts::launch_of(&thread),
                    ));
                    let prompt = crate::model::drafts::wire_prompt(&pending.draft);
                    super::drafts::save(model, thread.id, target, prompt, effects);
                }
                model
                    .envs
                    .entry(environment)
                    .or_default()
                    .launch_drafts
                    .push(crate::model::LaunchDraft {
                        thread: *thread,
                        draft: pending.draft,
                    });
            }
        }
        SubmissionTarget::Thread(thread)
            if active && model.selection.selected() == Some(thread) =>
        {
            restore_active_draft(model, pending.draft, effects);
        }
        SubmissionTarget::Thread(thread) => {
            let saved = model
                .envs
                .entry(environment)
                .or_default()
                .drafts
                .entry(thread)
                .or_default();
            prepend_draft(saved, pending.draft);
            if active {
                let prompt = crate::model::drafts::wire_prompt(saved);
                super::drafts::save(
                    model,
                    crate::model::drafts::thread_draft(thread),
                    viz_client::protocol::DraftTarget::Thread { thread },
                    prompt,
                    effects,
                );
            }
        }
    }
}

pub(super) fn apply_attachments_loaded(
    model: &mut Model,
    scope: u64,
    target: AttachmentTarget,
    loaded: LoadedAttachments,
    effects: &mut Vec<Effect>,
) {
    if scope != model.connection.epoch || !model.connection.live.attachment_reads.remove(&target) {
        return;
    }
    let mut errors = loaded.errors;
    if !loaded.attachments.is_empty() {
        let env = model.active_env_key().to_owned();
        let target_draft = match target {
            AttachmentTarget::Draft(id) => {
                if model
                    .selection
                    .new_thread()
                    .is_some_and(|thread| thread.id == id)
                {
                    Some((true, &mut model.composer.draft))
                } else {
                    model
                        .cache_mut()
                        .launch_drafts
                        .iter_mut()
                        .find(|waiting| waiting.thread.id == id)
                        .map(|waiting| (false, &mut waiting.draft))
                }
            }
            AttachmentTarget::Thread(id) if model.selection.selected() == Some(id) => Some(
                model
                    .composer
                    .editing_queued
                    .as_mut()
                    .map_or((true, &mut model.composer.draft), |edit| {
                        (false, &mut edit.ordinary)
                    }),
            ),
            AttachmentTarget::Queued { thread, run }
                if model.selection.selected() == Some(thread)
                    && model
                        .composer
                        .editing_queued
                        .as_ref()
                        .is_some_and(|edit| edit.run == run) =>
            {
                Some((true, &mut model.composer.draft))
            }
            AttachmentTarget::Queued { run, .. } => model
                .cache_mut()
                .queued_drafts
                .get_mut(&run)
                .map(|draft| (false, draft)),
            AttachmentTarget::Thread(id) => Some((
                false,
                model
                    .envs
                    .entry(env)
                    .or_default()
                    .drafts
                    .entry(id)
                    .or_default(),
            )),
        };
        if let Some((is_active, draft)) = target_draft {
            let existing = &mut draft.attachments;
            let prior_len = existing.len();
            let mut size: usize = existing.iter().map(|file| file.bytes.len()).sum();
            for file in loaded.attachments {
                if size + file.bytes.len() > viz_client::protocol::limits::ATTACHMENT_TOTAL_BYTES {
                    errors.push(format!(
                        "{}: attachments exceed the message limit",
                        file.name
                    ));
                } else {
                    size += file.bytes.len();
                    existing.push(file);
                }
            }
            if existing.len() > prior_len {
                let refs = existing[prior_len..]
                    .iter()
                    .map(crate::model::DraftAttachment::pill)
                    .collect::<Vec<_>>();
                if is_active {
                    effects.push(Effect::Animate);
                    effects.push(Effect::SyncEdit(EditSync::InsertDraftRefs(refs)));
                } else {
                    viz_client::core::codec::append(draft, refs);
                }
            }
        }
    }
    if let AttachmentTarget::Draft(id) = target {
        model
            .cache_mut()
            .launch_drafts
            .retain(|waiting| waiting.thread.id != id || !waiting.draft.is_empty());
    }
    if !errors.is_empty() {
        effects.push(Effect::Toast {
            title: "Couldn’t attach files".into(),
            detail: Some(errors.join("\n")),
            tone: crate::ui::Tone::Danger,
        });
    }
}

fn restore_active_draft(model: &mut Model, recovery: DraftData, effects: &mut Vec<Effect>) {
    model.composer.draft_dirty = true;
    if let Some(edit) = model.composer.editing_queued.as_mut() {
        prepend_draft(&mut edit.ordinary, recovery);
        return;
    }
    let draft = &mut model.composer.draft;
    prepend_draft(draft, recovery);
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text: draft.text.clone(),
        pills: draft.pills.clone(),
    }));
}

fn prepend_draft(draft: &mut DraftData, mut recovery: DraftData) {
    if !recovery.text.is_empty() && !draft.text.is_empty() {
        recovery.text.push_str("\n\n");
    }
    let offset = recovery.text.len();
    recovery.text.push_str(&draft.text);
    recovery.pills.extend(draft.pills.drain(..).map(|mut pill| {
        pill.range.start += offset;
        pill.range.end += offset;
        pill
    }));
    if !draft.attachments.is_empty() {
        recovery.attachments.append(&mut draft.attachments);
    }
    *draft = recovery;
}
