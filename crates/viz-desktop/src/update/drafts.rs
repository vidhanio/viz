//! Keeps the open draft on the server and moves drafts between the composer
//! and the sidebar.

use std::mem;

use viz_client::protocol::{Draft, DraftId};

use super::selection::{clear_selection, focus_draft};
use crate::{
    effects::{EditSync, Effect, ServerEffect},
    model::{
        LaunchDraft, Model, PaneSwitch,
        drafts::{is_blank, wire_prompt},
        state::ActiveTarget,
        time::now_ms,
    },
};

/// Saves the open draft when it changed since the server last saw it, and
/// discards the server copy once it is emptied (sent or cleared).
pub(super) fn sync(model: &mut Model, effects: &mut Vec<Effect>) {
    if model.composer.editing_queued.is_some() || model.launch_sending() {
        return;
    }
    let Some((id, target)) = model.open_draft_target() else {
        return;
    };
    let previous = model.composer.draft_target.as_ref();
    if !model.composer.draft_dirty && previous.is_none_or(|(_, previous)| *previous == target) {
        return;
    }
    model.composer.draft_dirty = false;
    let prompt = wire_prompt(&model.composer.draft);
    if is_blank(&prompt) {
        if model.composer.draft_target.take().is_some() {
            write(model, id, None, effects);
        }
    } else {
        model.composer.draft_target = Some((id, target.clone()));
        save(model, id, target, prompt, effects);
    }
}

pub(super) fn save(
    model: &mut Model,
    id: DraftId,
    target: viz_client::protocol::DraftTarget,
    prompt: viz_client::protocol::Prompt,
    effects: &mut Vec<Effect>,
) {
    if is_blank(&prompt) {
        return;
    }
    write(
        model,
        id,
        Some(Draft {
            id,
            target,
            prompt,
            updated_at: now_ms(),
        }),
        effects,
    );
}

/// Puts the open draft away: flushes it, then parks the selected thread's
/// composer text or the unlaunched thread in the cache.
pub(super) fn leave(model: &mut Model, effects: &mut Vec<Effect>) {
    super::composer_actions::leave_queued(model);
    if model.launch_sending()
        && !model.composer.draft.is_empty()
        && let Some(draft) = model.selection.new_thread_mut()
    {
        draft.id = DraftId::new();
        model.composer.draft_target = None;
        model.composer.draft_dirty = true;
    }
    sync(model, effects);
    model.composer.draft_target = None;
    model.composer.draft_dirty = false;
    let draft = mem::take(&mut model.composer.draft);
    match mem::take(&mut model.selection.target) {
        ActiveTarget::Draft(thread)
            if !draft.is_empty()
                || model
                    .connection
                    .live
                    .attachment_reads
                    .contains(&crate::model::AttachmentTarget::Draft(thread.id)) =>
        {
            model.cache_mut().launch_drafts.push(LaunchDraft {
                thread: *thread,
                draft,
            });
        }
        ActiveTarget::Thread(thread) => {
            if draft.is_empty() {
                model.cache_mut().drafts.remove(&thread);
            } else {
                model.cache_mut().drafts.insert(thread, draft);
            }
        }
        _ => {}
    }
}

/// Marks the composer's freshly restored draft as what the server holds.
pub(super) fn entered(model: &mut Model) {
    model.composer.draft_dirty = false;
    model.composer.draft_target = (!model.composer.draft.is_empty())
        .then(|| model.open_draft_target())
        .flatten();
}

/// Reopens a waiting unlaunched thread's draft in the composer.
pub(super) fn open(model: &mut Model, id: DraftId, effects: &mut Vec<Effect>) {
    let cache = model.cache_mut();
    let Some(index) = cache
        .launch_drafts
        .iter()
        .position(|waiting| waiting.thread.id == id)
    else {
        return;
    };
    let LaunchDraft { thread, draft, .. } = cache.launch_drafts.remove(index);
    model.selection.switch = PaneSwitch::Fade;
    clear_selection(model, effects);
    effects.push(Effect::Server(ServerEffect::ClearSelection));
    super::load_harnesses(model, effects);
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text: draft.text.clone(),
        pills: draft.pills.clone(),
    }));
    model.selection.target = crate::model::state::ActiveTarget::Draft(Box::new(thread));
    model.composer.draft = draft;
    entered(model);
    effects.push(focus_draft());
}

/// Throws away a draft, open or waiting.
pub(super) fn discard(model: &mut Model, id: DraftId, effects: &mut Vec<Effect>) {
    if model
        .selection
        .new_thread()
        .is_some_and(|thread| thread.id == id)
    {
        model.selection.target = crate::model::state::ActiveTarget::Home;
        model.composer.draft_target = None;
        model.composer.draft_dirty = false;
        clear_selection(model, effects);
    } else {
        model
            .cache_mut()
            .launch_drafts
            .retain(|waiting| waiting.thread.id != id);
    }
    write(model, id, None, effects);
}

pub(super) fn write(
    model: &mut Model,
    id: DraftId,
    draft: Option<Draft>,
    effects: &mut Vec<Effect>,
) {
    let ticket = model.ticket();
    model.cache_mut().draft_writes.insert(
        id,
        crate::model::drafts::DraftWrite {
            ticket,
            draft: draft.clone(),
            ack: None,
        },
    );
    if model.connected() {
        effects.push(Effect::Server(ServerEffect::WriteDraft {
            session: model.connection.live.id,
            ticket,
            id,
            draft,
        }));
    }
}

pub(super) fn resend(model: &Model, effects: &mut Vec<Effect>) {
    for (&id, write) in &model.cache().draft_writes {
        if write.ack.is_none() {
            effects.push(Effect::Server(ServerEffect::WriteDraft {
                session: model.connection.live.id,
                ticket: write.ticket,
                id,
                draft: write.draft.clone(),
            }));
        }
    }
}
