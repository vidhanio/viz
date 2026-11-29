//! Pure composer helper transitions: sending/queueing prompts with
//! typed references, `@`/`^`/`&`/`/`/`$` completion acceptance, prompt history
//! recall, and queued message editing.

use std::{mem, time::Duration};

use viz_client::protocol::{FileRoot, LaunchThread, RunId, SendInput, SendMode};

/// Scroll list key of the composer completion popup.
pub const COMPLETION_LIST: &str = "composer-completion";

use super::{
    NavKey,
    selection::{focus_draft, prepare_draft},
};
use crate::{
    effects::{EditSync, EditTarget, Effect, ServerEffect},
    model::{
        BuiltinCommand, CompletionChoice, CompletionKind, DraftCursor, Model, NewThread,
        TimelineItem, completion_choice_at, completion_count, completion_model_choice,
        completion_token_at, matching_models, step_index,
        submission::{self, PendingSubmission, Submission, SubmissionKey, SubmissionTarget},
    },
};

/// Debounce delay before firing `@` file search RPCs while typing a query.
const FILE_DELAY: Duration = Duration::from_millis(35);

pub(super) fn send_input(
    model: &mut Model,
    explicit_mode: Option<SendMode>,
    effects: &mut Vec<Effect>,
) {
    if !model.can_send(&model.composer.draft.text) {
        return;
    }
    if model.composer.editing_queued.is_some() {
        submit_queued_edit(model, effects);
        return;
    }
    if model.selection.selected().is_none() && model.selection.new_thread().is_none() {
        super::selection::cancel_watch(model, effects);
        let draft = NewThread::new(None);
        model.selection.target = crate::model::state::ActiveTarget::Draft(Box::new(draft));
    }
    model.composer.draft_dirty = true;
    let mut submitted = mem::take(&mut model.composer.draft);
    let prompt = viz_client::core::codec::encode(&submitted);
    let environment = model.active_env_key().to_owned();
    let (target, request, fingerprint) = if let Some(thread) = model.selection.new_thread() {
        let harness = model
            .resolve_launch_harness(Some(thread))
            .map(|runner| runner.id.clone());
        let params = LaunchThread {
            placement: viz_client::protocol::Placement {
                project: thread.project.clone(),
                worktree: thread.worktree.clone(),
                harness,
                ..viz_client::protocol::Placement::default()
            },
            options: thread.options.clone(),
            access: thread.access.clone(),
            prompt: Some(prompt),
            ..LaunchThread::default()
        };
        let identity = submission::fingerprint(&environment, &params);
        let target = SubmissionTarget::Launch(Box::new(thread.clone()));
        (target, Submission::Launch(Box::new(params)), identity)
    } else if let Some(thread) = model.selection.selected() {
        if submitted.attachments.is_empty() {
            record_prompt_history(model, thread, &prompt);
        }
        let mode = if model.busy() {
            explicit_mode.or(Some(SendMode::Steer))
        } else {
            None
        };
        let mut input = SendInput {
            thread,
            prompt,
            request_id: None,
            mode: None,
        };
        let identity = submission::fingerprint(&environment, &input);
        input.mode = mode;
        (
            SubmissionTarget::Thread(thread),
            Submission::Send(input),
            identity,
        )
    } else {
        return;
    };
    let id = submitted
        .retry_submission
        .as_ref()
        .filter(|(_, previous)| *previous == fingerprint)
        .map_or_else(|| uuid::Uuid::new_v4().into(), |(id, _)| id.clone());
    submitted.retry_submission = Some((id.clone(), fingerprint));
    let key = SubmissionKey {
        environment,
        target: target.destination(),
        id,
    };
    let command = ServerEffect::Submit {
        session: model.connection.live.id,
        key: key.clone(),
        request,
        attachments: submitted.attachments.clone(),
    };
    model.submissions.insert(
        key,
        PendingSubmission {
            target,
            draft: submitted,
        },
    );
    model.composer.completion.reset();
    model.composer.open_picker = None;
    model.composer.history_cursor = None;
    model.composer.history_stash = None;
    effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::Draft)));
    effects.push(Effect::ScrollToBottom(model.timeline_page_key()));
    effects.push(Effect::Server(command));
}

fn submit_queued_edit(model: &mut Model, effects: &mut Vec<Effect>) {
    let (Some(thread), Some(edit)) = (
        model.selection.selected(),
        model.composer.editing_queued.take(),
    ) else {
        return;
    };
    let prompt = viz_client::core::codec::encode(&model.composer.draft);
    let text = edit.ordinary.text.clone();
    let pills = edit.ordinary.pills.clone();
    let draft = mem::replace(&mut model.composer.draft, edit.ordinary);
    model.composer.completion.reset();
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text,
        pills,
    }));
    effects.push(Effect::Server(ServerEffect::UpdateQueued {
        thread,
        run: edit.run,
        prompt,
        recovery: Box::new(crate::effects::DraftRecovery {
            environment: model.active_env_key().to_owned(),
            draft,
        }),
    }));
    effects.push(focus_draft());
}

fn record_prompt_history(
    model: &mut Model,
    thread: viz_client::protocol::ThreadId,
    prompt: &viz_client::protocol::Prompt,
) {
    model
        .cache_mut()
        .push_prompt_history(thread, prompt.clone());
}

pub(super) fn poll_completion(
    model: &mut Model,
    clock: f64,
    cursor: &DraftCursor,
    effects: &mut Vec<Effect>,
) {
    model.composer.draft_focused = cursor.focused;
    reconcile_completion_scope(model);
    if !model.connected() || model.composer.open_picker.is_some() {
        if model.composer.completion.token.is_some() {
            model.composer.completion.reset();
        }
        return;
    }
    let Some(token) = completion_token_at(
        &model.composer.draft.text,
        cursor,
        &model.composer.draft.pills,
    ) else {
        if model.composer.completion.token.is_some() {
            model.composer.completion.reset();
        }
        return;
    };
    if !model.composer.completion.matches(&token) {
        let kind = token.kind;
        let query = token.query.clone();
        model.composer.completion.advance(token);
        match kind {
            CompletionKind::File
                if model.selection.selected().is_some() || model.project_path().is_some() =>
            {
                let immediate = query.is_empty() || model.composer.completion.files.is_none();
                if immediate {
                    dispatch_file_search(model, query, effects);
                } else {
                    model.composer.completion.due = Some(clock + FILE_DELAY.as_secs_f64());
                    effects.push(Effect::WakeAfter(FILE_DELAY));
                }
            }
            _ => {}
        }
        return;
    }
    if model
        .composer
        .completion
        .due
        .is_some_and(|due| clock >= due)
    {
        model.composer.completion.due = None;
        match token.kind {
            CompletionKind::File => dispatch_file_search(model, token.query, effects),
            CompletionKind::Slash
            | CompletionKind::Model
            | CompletionKind::Thread
            | CompletionKind::Skill => {}
        }
    }
}

pub(super) fn reconcile_completion_scope(model: &mut Model) {
    let root = model.selection.selected().map_or_else(
        || {
            model.project_path().map(|project| FileRoot::Project {
                project: project.to_owned(),
            })
        },
        |thread| Some(FileRoot::Thread { thread }),
    );
    let completion = &mut model.composer.completion;
    if completion.root != root {
        completion.reset();
        completion.root = root;
    }
}

fn dispatch_file_search(model: &mut Model, query: String, effects: &mut Vec<Effect>) {
    let Some(root) = model.composer.completion.root.clone() else {
        return;
    };
    let request = model.ticket();
    model.composer.completion.request = Some(request);
    effects.push(Effect::Server(ServerEffect::SearchFiles {
        root,
        request,
        query,
    }));
}

pub(super) fn handle_completion_key(
    model: &mut Model,
    key: NavKey,
    cursor: &DraftCursor,
    effects: &mut Vec<Effect>,
) {
    if model.composer.completion.dismissed {
        return;
    }
    let Some(token) = completion_token_at(
        &model.composer.draft.text,
        cursor,
        &model.composer.draft.pills,
    )
    .filter(|token| model.composer.completion.matches(token)) else {
        return;
    };
    let count = completion_count(model, &token);
    match key {
        NavKey::Escape => {
            model.composer.completion.dismissed = true;
            model.composer.completion.due = None;
        }
        NavKey::Down | NavKey::Up => {
            let current = model.composer.completion.highlighted;
            if let Some(next) = step_index(Some(current), count, key == NavKey::Down) {
                model.composer.completion.highlighted = next;
                model.composer.completion.thinking_index = None;
                effects.push(Effect::ScrollIntoView {
                    list: COMPLETION_LIST,
                    item: format!("completion-row-{next}"),
                });
            }
        }
        NavKey::Left | NavKey::Right if token.kind == CompletionKind::Model && count > 0 => {
            let list = matching_models(model, &token.query);
            let index = model.composer.completion.highlighted.min(count - 1);
            if let Some(entry) = list.get(index)
                && !entry.thinking_levels.is_empty()
            {
                let slots = entry.thinking_levels.len() + 1;
                let current_slot = entry
                    .effective_thinking(model.composer.completion.thinking_index)
                    .map_or(0, |level| level + 1);
                let next_slot = if key == NavKey::Right {
                    (current_slot + 1) % slots
                } else {
                    (current_slot + slots - 1) % slots
                };
                model.composer.completion.thinking_index = next_slot.checked_sub(1);
            }
        }
        NavKey::Enter | NavKey::Tab if count > 0 => {
            let index = model.composer.completion.highlighted.min(count - 1);
            choose_completion(model, index, cursor, effects);
        }
        _ => {}
    }
}

pub(super) fn choose_completion(
    model: &mut Model,
    index: usize,
    cursor: &DraftCursor,
    effects: &mut Vec<Effect>,
) {
    let Some(token) = completion_token_at(
        &model.composer.draft.text,
        cursor,
        &model.composer.draft.pills,
    )
    .filter(|token| model.composer.completion.matches(token)) else {
        return;
    };
    let Some(choice) = completion_choice_at(model, &token, index) else {
        return;
    };
    apply_completion_choice(model, &token, choice, effects);
}

pub(super) fn choose_completion_thinking(
    model: &mut Model,
    index: usize,
    thinking: Option<usize>,
    cursor: &DraftCursor,
    effects: &mut Vec<Effect>,
) {
    let Some(token) = completion_token_at(
        &model.composer.draft.text,
        cursor,
        &model.composer.draft.pills,
    )
    .filter(|token| model.composer.completion.matches(token)) else {
        return;
    };
    let Some(choice) = completion_model_choice(model, &token, index, thinking) else {
        return;
    };
    apply_completion_choice(model, &token, choice, effects);
}

fn apply_completion_choice(
    model: &mut Model,
    token: &crate::model::CompletionToken,
    choice: CompletionChoice,
    effects: &mut Vec<Effect>,
) {
    let start = token.range.start;
    let end = token.range.end;
    let trailing = model.composer.draft.text.get(end..).unwrap_or_default();
    let needs_space = !trailing.starts_with(char::is_whitespace);
    model.composer.completion.reset();
    match choice {
        CompletionChoice::Builtin(BuiltinCommand::Model) => {
            clear_token_range(start, end, effects);
            effects.extend(super::model_picker::update(
                model,
                super::ModelPickerMsg::Toggle,
            ));
        }
        CompletionChoice::Builtin(BuiltinCommand::New) => {
            remove_draft_range(&mut model.composer.draft, start, end);
            model.composer.draft_dirty = true;
            clear_token_range(start, end, effects);
            let project = model.project().cloned();
            let draft = NewThread::new(project.as_ref());
            prepare_draft(model, draft, effects);
        }
        CompletionChoice::Builtin(BuiltinCommand::Compact) => {
            if start == 0
                && end == model.composer.draft.text.len()
                && model.selection.selected().is_some()
                && !model.busy()
            {
                model.composer.draft.text = "/compact".into();
                send_input(model, None, effects);
            } else {
                replace_plain(start, end, "/compact", needs_space, effects);
            }
        }
        CompletionChoice::SlashText(cmd) => {
            replace_plain(start, end, &cmd, needs_space, effects);
        }
        CompletionChoice::Pill { target, label } => {
            effects.push(Effect::SyncEdit(EditSync::InsertDraftPill {
                start,
                end,
                id: viz_client::core::PillRef::new(target).mark(),
                label,
                trailing_space: needs_space,
            }));
            effects.push(focus_draft());
        }
    }
}

fn remove_draft_range(draft: &mut crate::model::DraftData, start: usize, end: usize) {
    let start = start.min(draft.text.len());
    let end = end.min(draft.text.len()).max(start);
    if start == end || !draft.text.is_char_boundary(start) || !draft.text.is_char_boundary(end) {
        return;
    }
    draft.text.drain(start..end);
    let delta = end - start;
    draft
        .pills
        .retain(|pill| pill.range.end <= start || pill.range.start >= end);
    for pill in &mut draft.pills {
        if pill.range.start >= end {
            pill.range.start -= delta;
            pill.range.end -= delta;
        }
    }
}

fn clear_token_range(start: usize, end: usize, effects: &mut Vec<Effect>) {
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftRange {
        start,
        end,
        insertion: String::new(),
    }));
}

fn replace_plain(
    start: usize,
    end: usize,
    text: &str,
    needs_space: bool,
    effects: &mut Vec<Effect>,
) {
    let mut insertion = text.to_owned();
    if needs_space {
        insertion.push(' ');
    }
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftRange {
        start,
        end,
        insertion,
    }));
    effects.push(focus_draft());
}

pub(super) fn step_history(model: &mut Model, up: bool, effects: &mut Vec<Effect>) {
    let Some(thread) = model.selection.selected() else {
        return;
    };
    let entries = thread_prompt_history(model, thread);
    if entries.is_empty() {
        return;
    }
    let last = entries.len() - 1;
    let next_idx = match (model.composer.history_cursor.map(|idx| idx.min(last)), up) {
        (None, true) => {
            model.composer.history_stash = Some(model.composer.draft.clone());
            Some(last)
        }
        (None, false) => return,
        (Some(idx), true) => Some(idx.saturating_sub(1)),
        (Some(idx), false) if idx < last => Some(idx + 1),
        (Some(_), false) => None,
    };
    model.composer.history_cursor = next_idx;
    if let Some(prompt) = next_idx.and_then(|idx| entries.get(idx)) {
        load_prompt(model, prompt, effects);
    } else if let Some(stashed) = model.composer.history_stash.take() {
        let text = stashed.text.clone();
        let pills = stashed.pills.clone();
        model.composer.draft = stashed;
        model.composer.draft_dirty |= model.composer.editing_queued.is_none();
        effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
            text,
            pills,
        }));
    }
}

/// Ends prompt recall after the transcript the cursor indexed was replaced
/// (baseline reset, detached jump, or return to the live tail).
///
/// The cursor indexes [`thread_prompt_history`], which is rebuilt from the
/// current transcript window; a cursor carried across a window swap would
/// point at an unrelated prompt or past the end of a shorter list.
pub(super) fn end_history_recall(model: &mut Model) {
    model.composer.history_cursor = None;
    model.composer.history_stash = None;
}

/// Transcript prompts in order, then locally sent prompts the transcript does
/// not show yet (in flight, or outside the loaded window).
///
/// Local prompts already echoed by the transcript are skipped so each sent
/// prompt is recalled once instead of twice (transcript copy plus local
/// copy) after the server commits it.
fn thread_prompt_history(
    model: &Model,
    thread: viz_client::protocol::ThreadId,
) -> Vec<viz_client::protocol::Prompt> {
    let mut history: Vec<_> = model
        .transcript()
        .items
        .iter()
        .filter_map(|item| match item {
            TimelineItem::User(user) if !user.prompt.text.trim().is_empty() => {
                Some(user.prompt.clone())
            }
            _ => None,
        })
        .collect();
    let committed = history.len();
    if let Some(local) = model.cache().prompt_history.get(&thread) {
        for prompt in local {
            if !history[..committed].contains(prompt) && history.last() != Some(prompt) {
                history.push(prompt.clone());
            }
        }
    }
    history
}

pub(super) fn edit_queued(model: &mut Model, run: RunId, effects: &mut Vec<Effect>) {
    let Some(prompt) = model
        .thread_state()
        .and_then(|state| state.queue.iter().find(|item| item.run == run))
        .map(|queued| queued.prompt.clone())
    else {
        return;
    };
    if model
        .composer
        .editing_queued
        .as_ref()
        .is_some_and(|edit| edit.run == run)
    {
        return;
    }
    leave_queued(model);
    let draft = model
        .cache_mut()
        .queued_drafts
        .remove(&run)
        .unwrap_or_else(|| viz_client::core::codec::decode(&prompt));
    let ordinary = mem::replace(&mut model.composer.draft, draft);
    model.composer.editing_queued =
        Some(crate::model::composer_state::QueuedEdit { run, ordinary });
    model.composer.completion.reset();
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text: model.composer.draft.text.clone(),
        pills: model.composer.draft.pills.clone(),
    }));
    effects.push(focus_draft());
}

pub(super) fn load_prompt(
    model: &mut Model,
    prompt: &viz_client::protocol::Prompt,
    effects: &mut Vec<Effect>,
) {
    model.composer.draft = viz_client::core::codec::decode(prompt);
    model.composer.draft_dirty |= model.composer.editing_queued.is_none();
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text: model.composer.draft.text.clone(),
        pills: model.composer.draft.pills.clone(),
    }));
}

pub(super) fn cancel_edit_queued(model: &mut Model, effects: &mut Vec<Effect>) {
    let Some(edit) = model.composer.editing_queued.take() else {
        return;
    };
    let restored = edit.ordinary;
    let text = restored.text.clone();
    let pills = restored.pills.clone();
    model.composer.draft = restored;
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text,
        pills,
    }));
    effects.push(focus_draft());
}

/// Ends the active queued edit and puts the ordinary draft back before parking.
pub(super) fn leave_queued(model: &mut Model) {
    if let Some(edit) = model.composer.editing_queued.take() {
        let queued = mem::replace(&mut model.composer.draft, edit.ordinary);
        model.cache_mut().insert_queued_draft(edit.run, queued);
    }
}
