//! Keeps the open draft on the server and moves drafts between the composer
//! and the sidebar.

use std::mem;

use viz_client::protocol::{Draft, DraftId};

use super::selection::{clear_selection, focus_draft};
use crate::{
    effects::{EditSync, Effect, ServerEffect},
    model::{LaunchDraft, Model, PaneSwitch, drafts::is_blank, time::now_ms},
};

/// Saves the open draft when it changed since the server last saw it, and
/// discards the server copy once it is emptied (sent or cleared).
pub(super) fn sync(model: &mut Model, effects: &mut Vec<Effect>) {
    if !model.connected() {
        return;
    }
    let Some(open) = model.open_draft() else {
        return;
    };
    if model
        .composer
        .synced
        .as_ref()
        .is_some_and(|(id, ..)| *id != open.0)
    {
        model.composer.synced = None;
    }
    if is_blank(&open.2) {
        if let Some((id, ..)) = model.composer.synced.take() {
            effects.push(Effect::Server(ServerEffect::DeleteDraft(id)));
        }
        return;
    }
    if model.composer.synced.as_ref() != Some(&open) {
        let (id, target, prompt) = open.clone();
        effects.push(Effect::Server(ServerEffect::SaveDraft(Draft {
            id,
            target,
            prompt,
            updated_at: now_ms(),
        })));
        model.composer.synced = Some(open);
    }
}

/// Puts the open draft away: flushes it, then parks the selected thread's
/// composer text or the unlaunched thread in the cache.
pub(super) fn leave(model: &mut Model, effects: &mut Vec<Effect>) {
    sync(model, effects);
    model.composer.synced = None;
    let draft = mem::take(&mut model.composer.draft);
    if let Some(thread) = model.selection.new_thread.take() {
        if !draft.is_empty() && !thread.sending {
            model
                .cache_mut()
                .launch_drafts
                .push(LaunchDraft { thread, draft });
        }
    } else if let Some(thread) = model.selection.selected.take() {
        if draft.is_empty() {
            model.cache_mut().drafts.remove(&thread);
        } else {
            model.cache_mut().drafts.insert(thread, draft);
        }
    }
}

/// Marks the composer's freshly restored draft as what the server holds.
pub(super) fn entered(model: &mut Model) {
    model.composer.synced = model
        .open_draft()
        .filter(|(_, _, prompt)| !is_blank(prompt));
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
    let LaunchDraft {
        mut thread, draft, ..
    } = cache.launch_drafts.remove(index);
    model.selection.switch = PaneSwitch::Fade;
    clear_selection(model, effects);
    effects.push(Effect::Server(ServerEffect::ClearSelection));
    thread.loading_choices = true;
    effects.push(Effect::Server(ServerEffect::LoadDraft(id)));
    effects.push(Effect::SyncEdit(EditSync::ReplaceDraftWithPills {
        text: draft.text.clone(),
        pills: draft.pills.clone(),
    }));
    model.selection.new_thread = Some(thread);
    model.composer.draft = draft;
    entered(model);
    effects.push(focus_draft());
}

/// Throws away a draft, open or waiting.
pub(super) fn discard(model: &mut Model, id: DraftId, effects: &mut Vec<Effect>) {
    if model
        .selection
        .new_thread
        .as_ref()
        .is_some_and(|thread| thread.id == id)
    {
        model.selection.new_thread = None;
        model.composer.synced = None;
        clear_selection(model, effects);
    } else {
        model
            .cache_mut()
            .launch_drafts
            .retain(|waiting| waiting.thread.id != id);
    }
    effects.push(Effect::Server(ServerEffect::DeleteDraft(id)));
}
