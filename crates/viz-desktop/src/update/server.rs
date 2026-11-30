//! Pure transitions for server responses, push notifications, and optimistic
//! rollbacks.

use viz_client::protocol::{ConfigOption, Harness, ThreadId};

pub use super::server_msg::ServerMsg;
use super::{
    selection::{clear_selection, focus_draft, show_thread},
    server_sync::{
        apply_attachments_loaded, apply_history_loaded, apply_select_failed, apply_thread_state,
        apply_thread_view, apply_workspace_delta, apply_workspace_sync, finish_submission,
        is_active_env, recover_submissions,
    },
    timeline::{apply_entry_loaded, apply_thread_forked},
};
use crate::{
    effects::{Effect, ServerEffect},
    model::{
        AsyncSlot, Model, PaletteSearch, SessionId, Status,
        state::{ThreadWatch, WatchPhase},
    },
};

#[expect(
    clippy::too_many_lines,
    reason = "single exhaustive dispatch over every typed server response and notification"
)]
pub(super) fn update(model: &mut Model, msg: ServerMsg) -> Vec<Effect> {
    let mut effects = Vec::new();
    if let Some((watch, baseline)) = watch_scope(&msg) {
        if baseline && model.selection.watch.requested() == Some(watch) {
            model.selection.watch = WatchPhase::Live(watch);
            show_thread(model, watch.thread, false, &mut effects);
            if let Some((target, prompt)) = model.selection.fork_prompt.take()
                && target == watch.thread
            {
                super::composer_actions::load_prompt(model, &prompt, &mut effects);
                model.composer.draft_dirty = true;
            }
        }
        if model.selection.watch.live() != Some(watch)
            || model.selection.selected() != Some(watch.thread)
        {
            return effects;
        }
    }
    match msg {
        ServerMsg::Git(msg) => return super::git::update(model, msg),
        ServerMsg::Endpoint(endpoint) => {
            model.connection.endpoint = Some(endpoint);
        }
        ServerMsg::StatusChanged(status) => {
            if matches!(status, Status::Error(_) | Status::Incompatible(_)) {
                recover_submissions(model, &mut effects);
                model.selection.fork_request = None;
                model.selection.fork_prompt = None;
                model.timeline.entry_actions.clear();
                model.palette.invalidate();
                model.palette.pages.request = None;
                for page in &mut model.palette.pages.stack {
                    use crate::model::projects::PagePhase;
                    if !matches!(page.phase, PagePhase::Idle) {
                        page.phase = PagePhase::Idle;
                        page.error = Some("Server disconnected".into());
                    }
                }
                if let Some(preview) = &mut model.timeline.file_preview
                    && matches!(
                        preview.body,
                        crate::model::timeline::FilePreviewBody::Loading
                    )
                {
                    preview.body = crate::model::timeline::FilePreviewBody::Error(
                        "Server disconnected".into(),
                    );
                }
                model.cache_mut().edits.clear();
                model.composer.model_menu.loading_levels = None;
                model.connection.reset_session(SessionId(0));
                model.selection.watch = WatchPhase::Closed;
            }
            model.connection.status = status;
        }
        ServerMsg::Connected {
            session,
            version,
            environment,
            local_host,
            rev,
            environments,
            harnesses,
            projects,
            drafts,
            threads,
            tasks,
            watched,
        } => {
            if model
                .connection
                .environment
                .as_deref()
                .is_some_and(|expected| expected != environment)
            {
                return effects;
            }
            model.connection.reset_session(session);
            model.selection.watch = crate::model::state::WatchPhase::Closed;
            model.connection.live.local_host = local_host;
            model.connection.status = Status::Connected { version };
            model.connection.environment = Some(environment);
            model
                .cache_mut()
                .draft_writes
                .retain(|_, write| write.ack.is_none());
            model.connection.environments = environments;
            refresh_harnesses(model, harnesses);
            if model.selection.new_thread().is_none() {
                if let Some(thread) = watched {
                    show_thread(model, thread, true, &mut effects);
                    model.selection.watch.begin(ThreadWatch {
                        thread,
                        generation: crate::model::Ticket::default(),
                    });
                    effects.push(focus_draft());
                } else {
                    clear_selection(model, &mut effects);
                }
            }
            apply_workspace_sync(model, rev, projects, threads, tasks, &mut effects);
            restore_drafts(model, drafts, rev, &mut effects);
            super::drafts::resend(model, &mut effects);
        }
        ServerMsg::RequestAnswered { request, result } => {
            return super::requests::update(
                model,
                super::requests::RequestMsg::Finished(request, result),
            );
        }
        ServerMsg::WorkspaceSynced {
            environment,
            rev,
            projects,
            drafts,
            threads,
            tasks,
        } if is_active_env(model, &environment) => {
            model.connection.environment.get_or_insert(environment);
            apply_workspace_sync(model, rev, projects, threads, tasks, &mut effects);
            restore_drafts(model, drafts, rev, &mut effects);
        }
        ServerMsg::WorkspaceDelta {
            environment,
            rev,
            changes,
        } if is_active_env(model, &environment) => {
            model.connection.environment.get_or_insert(environment);
            apply_workspace_delta(model, rev, changes, &mut effects);
        }
        ServerMsg::TasksSynced { environment, tasks } if is_active_env(model, &environment) => {
            model.connection.environment.get_or_insert(environment);
            model.cache_mut().tasks = tasks;
        }
        ServerMsg::WorkspaceSynced { .. }
        | ServerMsg::WorkspaceDelta { .. }
        | ServerMsg::TasksSynced { .. } => {}
        ServerMsg::HarnessesChanged => super::load_harnesses(model, &mut effects),
        ServerMsg::HarnessesSynced { ticket, result } => {
            if model.connection.live.harness_request != Some(ticket) {
                return effects;
            }
            model.connection.live.harness_request = None;
            match result {
                Ok(harnesses) => refresh_harnesses(model, harnesses),
                Err(detail) => effects.push(Effect::Toast {
                    title: "Couldn’t load harnesses".into(),
                    detail: Some(detail),
                    tone: crate::ui::Tone::Danger,
                }),
            }
        }
        ServerMsg::ThreadState { thread, state, .. } => {
            apply_thread_state(model, thread, *state, &mut effects);
        }
        ServerMsg::ThreadLive { thread, delta, .. } => {
            let open = model.cache_mut().open_thread_mut(thread);
            open.transcript.apply_live_delta(*delta);
            if model.selection.selected() == Some(thread) && model.timeline.far_from_bottom {
                model.timeline.unseen_activity = true;
            }
        }
        ServerMsg::ThreadView {
            thread,
            entries,
            reset,
            before,
            ..
        } => {
            if !reset
                && model.selection.selected() == Some(thread)
                && model.timeline.far_from_bottom
            {
                model.timeline.unseen_activity = true;
            }
            apply_thread_view(model, thread, &entries, reset, before, &mut effects);
        }
        ServerMsg::HistoryLoaded {
            ticket,
            thread,
            anchor,
            page,
            ..
        } => {
            apply_history_loaded(model, thread, (anchor, ticket), page, &mut effects);
        }
        ServerMsg::SelectFailed {
            generation,
            failed,
            previous,
            error,
        } => apply_select_failed(
            model,
            ThreadWatch {
                thread: failed,
                generation,
            },
            previous,
            error,
            &mut effects,
        ),
        ServerMsg::Configured(ticket) => {
            let menu = &mut model.composer.model_menu;
            if menu
                .loading_levels
                .as_ref()
                .is_some_and(|(current, _)| *current == ticket)
            {
                menu.loading_levels = None;
            }
        }
        ServerMsg::HarnessOptionsLoaded {
            ticket,
            environment,
            harness,
            model: requested_model,
            result,
        } => {
            if model.connection.environment.as_deref() != Some(environment.as_str()) {
                return effects;
            }
            let current = model
                .composer
                .model_menu
                .loading_levels
                .as_ref()
                .is_some_and(|(current, _)| *current == ticket)
                && crate::model::picker_scope(model).is_some_and(|scope| scope.harness == harness)
                && model
                    .composer
                    .model_menu
                    .loading_levels
                    .as_ref()
                    .map(|(_, value)| value.as_str())
                    == Some(requested_model.as_str());
            if !current {
                return effects;
            }
            model.composer.model_menu.loading_levels = None;
            match result {
                Ok(options) => {
                    if let Some(runner) = model
                        .cache_mut()
                        .harnesses
                        .iter_mut()
                        .find(|runner| runner.id == harness)
                    {
                        retain_model_effort(&mut runner.options, &options);
                    }
                }
                Err(error) => {
                    effects.push(Effect::Toast {
                        title: "Couldn’t load model options".into(),
                        detail: Some(error),
                        tone: crate::ui::Tone::Danger,
                    });
                }
            }
        }
        ServerMsg::DraftWriteFailed { id, ticket, detail } => {
            let writes = &mut model.cache_mut().draft_writes;
            if writes.get(&id).is_some_and(|write| write.ticket == ticket) {
                writes.remove(&id);
                effects.push(Effect::Toast {
                    title: "Couldn’t save draft change".into(),
                    detail: Some(detail),
                    tone: crate::ui::Tone::Danger,
                });
            }
        }
        ServerMsg::DraftWritten { id, ticket, rev } => {
            if let Some(write) = model.cache_mut().draft_writes.get_mut(&id)
                && write.ticket == ticket
            {
                write.ack = Some(rev);
                write.draft = None;
            }
        }
        ServerMsg::SubmissionFinished { key, outcome } => {
            finish_submission(model, key, outcome, &mut effects);
        }
        ServerMsg::QueuedEditFailed {
            run,
            recovery,
            detail,
        } => {
            let cache = model.envs.entry(recovery.environment).or_default();
            cache.insert_queued_draft(run, recovery.draft);
            effects.push(Effect::Toast {
                title: "Couldn’t update queued input".into(),
                detail: Some(detail),
                tone: crate::ui::Tone::Danger,
            });
        }
        ServerMsg::ProjectPalette {
            environment,
            request,
            result,
        } => {
            if is_active_env(model, &environment) {
                super::projects::reply(model, request, *result, &mut effects);
            }
        }
        ServerMsg::CheckoutsLoaded {
            ticket,
            environment,
            project,
            result,
        } => {
            if model.connection.environment.as_deref() != Some(environment.as_str()) {
                return effects;
            }
            if model
                .cache()
                .checkouts
                .get(&project)
                .and_then(AsyncSlot::ticket)
                != Some(ticket)
            {
                return effects;
            }
            match result {
                Ok(checkouts) => {
                    model
                        .cache_mut()
                        .insert_checkout(project, AsyncSlot::Ready(checkouts));
                }
                Err(error) => {
                    model
                        .cache_mut()
                        .insert_checkout(project, AsyncSlot::Error(error.clone()));
                    effects.push(Effect::Toast {
                        title: "Couldn’t list branches".into(),
                        detail: Some(error),
                        tone: crate::ui::Tone::Danger,
                    });
                }
            }
        }
        ServerMsg::FileSearchResult { request, result } => {
            if model.composer.completion.request == Some(request) {
                model.composer.completion.files_query = model
                    .composer
                    .completion
                    .token
                    .as_ref()
                    .map(|token| token.query.clone());
                model.composer.completion.files = Some(result);
            }
        }
        ServerMsg::ThreadSearchResult { request, result } => {
            if model.palette.open
                && matches!(model.palette.search, PaletteSearch::Pending(ticket) if ticket == request)
            {
                model.palette.search = PaletteSearch::Complete(result);
            }
        }
        ServerMsg::AttachmentsLoaded {
            scope,
            target,
            loaded,
        } => apply_attachments_loaded(model, scope, target, loaded, &mut effects),
        ServerMsg::Triaged {
            thread,
            settled,
            undo_title,
            prior,
        } => {
            super::sidebar_triage::triaged(model, thread, settled, undo_title, prior, &mut effects);
        }
        ServerMsg::MutationOk { op_id, rev } => {
            let cache = model.cache_mut();
            cache.edits.acknowledge(op_id, rev, cache.rev);
        }
        ServerMsg::MutationFailed {
            op_id,
            title,
            detail,
        } => {
            model.cache_mut().edits.finish(op_id);
            effects.push(Effect::Toast {
                title,
                detail: Some(detail),
                tone: crate::ui::Tone::Danger,
            });
        }
        ServerMsg::RequestFailed { title, detail } => {
            effects.push(Effect::Toast {
                title,
                detail: Some(detail),
                tone: crate::ui::Tone::Danger,
            });
        }
        ServerMsg::ThreadForked {
            ticket,
            result,
            load_prompt,
        } => {
            if model.selection.fork_request == Some(ticket) {
                model.selection.fork_request = None;
                match result {
                    Ok(forked) => apply_thread_forked(model, *forked, load_prompt, &mut effects),
                    Err(detail) => effects.push(Effect::Toast {
                        title: "Couldn’t fork thread".into(),
                        detail: Some(detail),
                        tone: crate::ui::Tone::Danger,
                    }),
                }
            }
        }
        ServerMsg::EntryLoaded {
            ticket,
            thread,
            key,
            entry,
            result,
        } => {
            if model.connection.live.pending_entries.get(&(thread, entry)) == Some(&ticket) {
                apply_entry_loaded(model, thread, &key, entry, result, &mut effects);
            }
        }
        ServerMsg::FilePreviewLoaded { request, result } => {
            apply_file_preview_loaded(model, request, result, &mut effects);
        }
        ServerMsg::ThreadAttachmentLoaded {
            thread,
            id,
            preview_request,
            result,
        } => {
            apply_thread_attachment_loaded(
                model,
                thread,
                id,
                preview_request,
                result,
                &mut effects,
            );
        }
    }
    effects
}

fn apply_file_preview_loaded(
    model: &mut Model,
    request: crate::model::Ticket,
    result: Result<(viz_client::protocol::FileContent, Option<Vec<u8>>), String>,
    effects: &mut Vec<Effect>,
) {
    let Some(preview) = model.timeline.file_preview.as_mut() else {
        return;
    };
    if preview.request != request {
        return;
    }
    match result {
        Ok((content, image_bytes)) => {
            preview.path.clone_from(&content.path);
            match content.body {
                viz_client::protocol::FileBody::Text {
                    text,
                    start_line,
                    line_count,
                    total_lines,
                    ..
                } => {
                    let start = start_line.saturating_sub(1) as usize;
                    let (known_count, visible) = match &mut preview.body {
                        crate::model::timeline::FilePreviewBody::Text { lines, .. } => {
                            (lines.count, lines.visible_while_pending.take())
                        }
                        _ => (0, None),
                    };
                    let count = total_lines.map_or_else(
                        || known_count.max(start + line_count as usize + 64),
                        |total| total as usize,
                    );
                    if line_count == 0 && count > 0 && start >= count {
                        super::timeline::read_preview_window(
                            preview,
                            count.saturating_sub(32),
                            effects,
                        );
                        return;
                    }
                    let initial = matches!(
                        preview.body,
                        crate::model::timeline::FilePreviewBody::Loading
                    );
                    preview.body = crate::model::timeline::FilePreviewBody::Text {
                        lines: crate::model::PreviewLines::new(&preview.path, &text, start, count),
                        size: content.size,
                    };
                    if initial
                        && let Some(target) = preview
                            .lines
                            .map(|(line, _)| line.saturating_sub(1))
                            .filter(|&line| line > 0)
                    {
                        effects.push(crate::timeline::file_preview::scroll_to_line(target));
                    }
                    if let Some(visible) = visible {
                        super::timeline::file_preview_visible(model, request, visible, effects);
                    }
                }
                viz_client::protocol::FileBody::Image {} => {
                    if let Some(bytes) = image_bytes {
                        preview.body =
                            crate::model::timeline::FilePreviewBody::Image { size: content.size };
                        effects.push(Effect::DecodePreviewImage {
                            media_type: content.mime,
                            bytes,
                        });
                    } else {
                        preview.body = crate::model::timeline::FilePreviewBody::Error(
                            "Couldn’t download preview image".into(),
                        );
                    }
                }
                viz_client::protocol::FileBody::Binary { .. } => {
                    preview.body = crate::model::timeline::FilePreviewBody::Binary {
                        mime: content.mime,
                        size: content.size,
                    };
                }
            }
        }
        Err(error) => {
            preview.body = crate::model::timeline::FilePreviewBody::Error(error);
        }
    }
}

fn apply_thread_attachment_loaded(
    model: &mut Model,
    thread: ThreadId,
    id: String,
    preview_request: crate::model::timeline::AttachmentRead,
    result: Result<(String, Vec<u8>), String>,
    effects: &mut Vec<Effect>,
) {
    if let crate::model::timeline::AttachmentRead::Preview(req) = preview_request {
        match result {
            Ok((mime, bytes)) => {
                if model
                    .timeline
                    .file_preview
                    .as_ref()
                    .is_some_and(|p| p.request == req)
                {
                    super::timeline::apply_loaded_attachment_to_preview(
                        model, req, mime, bytes, effects,
                    );
                }
            }
            Err(error) => {
                if let Some(preview) = model.timeline.file_preview.as_mut()
                    && preview.request == req
                {
                    preview.body = crate::model::timeline::FilePreviewBody::Error(error);
                }
            }
        }
        return;
    }

    let crate::model::timeline::AttachmentRead::Inline(ticket) = preview_request else {
        return;
    };
    if model
        .open_thread()
        .and_then(|open| open.media_slots.get(&id))
        .and_then(AsyncSlot::ticket)
        != Some(ticket)
    {
        return;
    }
    let env = model.active_env_key().to_owned();
    let next = model
        .connection
        .live
        .finish_media(thread, &id, model.selection.selected());
    match result {
        Ok((mime, bytes)) => {
            let decodable = mime.starts_with("image/") && !bytes.is_empty();
            if let Some(open) = model.cache_mut().open_thread_existing_mut(thread) {
                let slot = open.media_slots.entry(id.clone()).or_default();
                if decodable {
                    slot.set_ready(());
                } else {
                    slot.set_error("Attachment has no image preview");
                }
            }
            if decodable {
                effects.push(Effect::DecodeThreadAttachmentImage {
                    environment: env,
                    thread,
                    id,
                    media_type: mime,
                    bytes,
                });
            }
        }
        Err(error) => {
            if let Some(open) = model.cache_mut().open_thread_existing_mut(thread) {
                open.media_slots.entry(id).or_default().set_error(error);
            }
        }
    }
    if let Some((next_thread, next_id)) = next
        && model.connected()
        && let Some(ticket) = model
            .open_thread()
            .and_then(|open| open.media_slots.get(&next_id))
            .and_then(AsyncSlot::ticket)
    {
        effects.push(Effect::Server(ServerEffect::ReadAttachment {
            thread: next_thread,
            id: next_id,
            preview_request: crate::model::timeline::AttachmentRead::Inline(ticket),
        }));
    }
}

/// Refreshes harness metadata while keeping profiles learned by model-specific
/// requests.
fn refresh_harnesses(model: &mut Model, mut harnesses: Vec<Harness>) {
    for runner in &mut harnesses {
        if let Some(previous) = model.harnesses().iter().find(|old| old.id == runner.id) {
            retain_model_effort(&mut runner.options, &previous.options);
        }
    }
    model.cache_mut().harnesses = harnesses;
}

/// Fills absent model effort profiles without changing the catalog's selected
/// defaults or the draft's explicit option overrides.
fn retain_model_effort(target: &mut [ConfigOption], source: &[ConfigOption]) {
    for option in target {
        let Some(previous) = source.iter().find(|previous| previous.id == option.id) else {
            continue;
        };
        for choice in option
            .choices
            .iter_mut()
            .filter(|choice| choice.thinking.is_none())
        {
            if let Some(prior) = previous
                .choices
                .iter()
                .find(|prior| prior.value == choice.value)
            {
                choice.thinking.clone_from(&prior.thinking);
            }
        }
    }
}

fn restore_drafts(
    model: &mut Model,
    drafts: Vec<viz_client::protocol::Draft>,
    rev: u64,
    effects: &mut Vec<Effect>,
) {
    if model.set_drafts(drafts, rev) {
        effects.push(Effect::SyncEdit(
            crate::effects::EditSync::ReplaceDraftWithPills {
                text: model.composer.draft.text.clone(),
                pills: model.composer.draft.pills.clone(),
            },
        ));
    }
}

const fn watch_scope(msg: &ServerMsg) -> Option<(ThreadWatch, bool)> {
    let (&thread, &generation, baseline) = match msg {
        ServerMsg::ThreadView {
            thread,
            generation,
            reset,
            ..
        } => (thread, generation, *reset),
        ServerMsg::ThreadState {
            thread, generation, ..
        }
        | ServerMsg::ThreadLive {
            thread, generation, ..
        }
        | ServerMsg::HistoryLoaded {
            thread, generation, ..
        } => (thread, generation, false),
        _ => return None,
    };
    Some((ThreadWatch { thread, generation }, baseline))
}

#[cfg(test)]
mod tests {
    //! What a reconnect, including one after a server restart, does to the
    //! selection. The connection task restores the selected thread's watch
    //! and reports `watched: None` when the server no longer has it.

    use viz_client::protocol::ThreadId;

    use crate::{
        model::{Model, SessionId, Status},
        scenes::data::{THREAD, list},
        update::{Msg, ServerMsg},
    };

    fn connected(session: u64, watched: Option<ThreadId>) -> Msg {
        Msg::Server(ServerMsg::Connected {
            session: SessionId(session),
            version: "test".into(),
            environment: "local".into(),
            local_host: true,
            rev: 1,
            environments: Vec::new(),
            harnesses: Vec::new(),
            projects: Vec::new(),
            drafts: Vec::new(),
            threads: list(),
            tasks: Vec::new(),
            watched,
        })
    }

    /// A live session with `THREAD` selected, then lost.
    fn lost_with_selection() -> Model {
        let mut model = Model::default();
        _ = super::super::update(&mut model, connected(1, Some(THREAD)), None);
        assert_eq!(model.selection.selected(), Some(THREAD));
        _ = super::super::update(
            &mut model,
            Msg::Server(ServerMsg::StatusChanged(Status::Error("lost".into()))),
            None,
        );
        assert!(!model.connected());
        assert_eq!(model.selection.selected(), Some(THREAD));
        model
    }

    #[test]
    fn reconnect_restores_the_watched_thread() {
        let mut model = lost_with_selection();
        _ = super::super::update(&mut model, connected(2, Some(THREAD)), None);
        assert!(model.connected());
        assert_eq!(model.connection.live.id, SessionId(2));
        assert_eq!(model.selection.selected(), Some(THREAD));
        assert_eq!(
            model.selection.watch.requested().map(|watch| watch.thread),
            Some(THREAD),
        );
    }

    #[test]
    fn reconnect_clears_a_thread_the_server_lost() {
        let mut model = lost_with_selection();
        _ = super::super::update(&mut model, connected(2, None), None);
        assert!(model.connected());
        assert_eq!(model.selection.selected(), None);
        assert_eq!(model.selection.watch.requested(), None);
    }
}
