//! Pure transitions for server responses, push notifications, and optimistic
//! rollbacks.

use viz_client::protocol::{ConfigOption, Harness, ThreadId};

pub use super::server_msg::ServerMsg;
use super::{
    selection::{clear_selection, focus_draft, show_thread},
    server_sync::{
        apply_attachments_loaded, apply_history_loaded, apply_launch_failed,
        apply_project_icon_loaded, apply_select_failed, apply_send_failed, apply_thread_created,
        apply_thread_state, apply_thread_triaged, apply_thread_view, apply_workspace_delta,
        apply_workspace_sync, is_active_env, rollback_optimistic,
    },
    timeline::{apply_entry_loaded, apply_thread_forked},
};
use crate::{
    effects::{Effect, ServerEffect},
    model::{AsyncSlot, Model, PaletteSearch, SessionId, Status},
};

#[expect(
    clippy::too_many_lines,
    reason = "single exhaustive dispatch over every typed server response and notification"
)]
pub(super) fn update(model: &mut Model, msg: ServerMsg) -> Vec<Effect> {
    let mut effects = Vec::new();
    match msg {
        ServerMsg::Git(msg) => return super::git::update(model, msg),
        ServerMsg::Endpoint(endpoint) => {
            model.connection.endpoint = Some(endpoint);
        }
        ServerMsg::StatusChanged(status) => {
            if matches!(status, Status::Error(_)) {
                model.connection.reset_session(SessionId(0));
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
            model.connection.live.local_host = local_host;
            model.connection.status = Status::Connected { version };
            model.connection.environment = Some(environment);
            model.connection.environments = environments;
            refresh_harnesses(model, harnesses);
            if model.selection.new_thread.is_none() {
                if let Some(thread) = watched {
                    show_thread(model, thread, &mut effects);
                    effects.push(focus_draft());
                } else {
                    clear_selection(model, &mut effects);
                }
            }
            apply_workspace_sync(model, rev, projects, threads, tasks, &mut effects);
            restore_drafts(model, drafts, &mut effects);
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
            restore_drafts(model, drafts, &mut effects);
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
        ServerMsg::HarnessesSynced(harnesses) => {
            refresh_harnesses(model, harnesses);
        }
        ServerMsg::ThreadState { thread, state } => {
            apply_thread_state(model, thread, *state, &mut effects);
        }
        ServerMsg::ThreadLive { thread, delta } => {
            let open = model.cache_mut().open_thread_mut(thread);
            open.transcript.apply_live_delta(*delta);
            if model.selection.selected == Some(thread) && model.timeline.far_from_bottom {
                model.timeline.unseen_activity = true;
            }
        }
        ServerMsg::ThreadView {
            thread,
            entries,
            reset,
            before,
        } => {
            if !reset && model.selection.selected == Some(thread) && model.timeline.far_from_bottom
            {
                model.timeline.unseen_activity = true;
            }
            apply_thread_view(model, thread, &entries, reset, before, &mut effects);
        }
        ServerMsg::HistoryLoaded {
            thread,
            anchor,
            page,
        } => {
            apply_history_loaded(model, thread, anchor, page, &mut effects);
        }
        ServerMsg::SelectFailed {
            failed,
            previous,
            error,
        } => apply_select_failed(model, failed, previous, error, &mut effects),
        ServerMsg::DraftHarnessesLoaded { draft, result } => {
            if model
                .selection
                .new_thread
                .as_ref()
                .is_none_or(|thread| thread.id != draft)
            {
                return effects;
            }
            match result {
                Some(Ok(harnesses)) => refresh_harnesses(model, harnesses),
                Some(Err(error)) => effects.push(Effect::Toast {
                    title: "Couldn’t load harnesses".into(),
                    detail: Some(error),
                }),
                None => {}
            }
            if let Some(thread) = model
                .selection
                .new_thread
                .as_mut()
                .filter(|thread| thread.id == draft)
            {
                thread.loading_choices = false;
            }
        }
        ServerMsg::HarnessOptionsLoaded {
            environment,
            harness,
            model: requested_model,
            result,
        } => {
            if model.connection.environment.as_deref() != Some(environment.as_str()) {
                return effects;
            }
            let current = crate::model::picker_scope(model)
                .is_some_and(|scope| scope.harness == harness)
                && model.composer.model_menu.loading_levels.as_deref()
                    == Some(requested_model.as_str());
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
                    if current {
                        model.composer.model_menu.loading_levels = None;
                    }
                }
                Err(error) if current => {
                    model.composer.model_menu.loading_levels = None;
                    effects.push(Effect::Toast {
                        title: "Couldn’t load model options".into(),
                        detail: Some(error),
                    });
                }
                Err(_) => {}
            }
        }
        ServerMsg::ThreadCreated { draft, thread } => {
            apply_thread_created(model, draft, thread, &mut effects);
        }
        ServerMsg::LaunchFailed {
            draft,
            recovery,
            title,
            detail,
        } => apply_launch_failed(model, draft, *recovery, title, detail, &mut effects),
        ServerMsg::SendFailed {
            thread,
            recovery,
            title,
            detail,
        } => apply_send_failed(
            model,
            thread,
            recovery.map(|recovery| *recovery),
            title,
            detail,
            &mut effects,
        ),
        ServerMsg::ProjectPalette {
            environment,
            request,
            result,
        } => {
            if model.connection.environment.as_deref().unwrap_or_default() == environment {
                super::projects::reply(model, request, *result, &mut effects);
            }
        }
        ServerMsg::CheckoutsLoaded {
            environment,
            project,
            result,
        } => {
            if model.connection.environment.as_deref() != Some(environment.as_str()) {
                return effects;
            }
            match result {
                Ok(checkouts) => {
                    model
                        .cache_mut()
                        .checkouts
                        .insert(project, AsyncSlot::Ready(checkouts));
                }
                Err(error) => {
                    model
                        .cache_mut()
                        .checkouts
                        .insert(project, AsyncSlot::Error(error.clone()));
                    effects.push(Effect::Toast {
                        title: "Couldn’t list branches".into(),
                        detail: Some(error),
                    });
                }
            }
        }
        ServerMsg::FileSearchResult { request, result } => {
            if model.composer.completion.request == request {
                model.composer.completion.files_query = model
                    .composer
                    .completion
                    .token
                    .as_ref()
                    .map(|token| token.query.clone());
                model.composer.completion.files = Some(result);
            }
        }
        ServerMsg::GitHubSearchResult { request, result } => {
            if model.composer.completion.request == request {
                model.composer.completion.github = Some(result);
            }
        }
        ServerMsg::ThreadSearchResult { request, result } => {
            if model.palette.open
                && model.palette.request == request
                && matches!(model.palette.search, PaletteSearch::Pending)
            {
                model.palette.search = PaletteSearch::Complete(result);
            }
        }
        ServerMsg::AttachmentsLoaded {
            scope,
            target,
            loaded,
        } => apply_attachments_loaded(model, scope, target, loaded, &mut effects),
        ServerMsg::MutationOk { op_id } => model.optimistic.commit(op_id),
        ServerMsg::ThreadTriaged {
            op_id,
            thread,
            lifecycle,
        } => {
            apply_thread_triaged(model, op_id, thread, *lifecycle);
        }
        ServerMsg::ThreadRetitled { thread, title } => {
            if let Some(summary) = model.cache_mut().summary_mut(thread) {
                summary.title = title;
            }
        }
        ServerMsg::ProjectIconLoaded {
            environment,
            project,
            etag,
            image,
        } => {
            apply_project_icon_loaded(model, &environment, &project, etag, image, &mut effects);
        }
        ServerMsg::MutationFailed {
            op_id,
            title,
            detail,
        } => {
            if let Some(undo) = model.optimistic.take(op_id) {
                rollback_optimistic(model, undo);
            }
            effects.push(Effect::Toast {
                title,
                detail: Some(detail),
            });
        }
        ServerMsg::RequestFailed { title, detail } => {
            effects.push(Effect::Toast {
                title,
                detail: Some(detail),
            });
        }
        ServerMsg::ThreadForked {
            forked,
            load_prompt,
        } => apply_thread_forked(model, *forked, load_prompt, &mut effects),
        ServerMsg::EntryLoaded {
            thread,
            key,
            entry,
            result,
        } => apply_entry_loaded(model, thread, &key, entry, result, &mut effects),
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
    request: u64,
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
                        crate::model::FilePreviewBody::Text { lines, .. } => {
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
                    let initial = matches!(preview.body, crate::model::FilePreviewBody::Loading);
                    preview.body = crate::model::FilePreviewBody::Text {
                        lines: crate::model::PreviewLines::new(&preview.path, &text, start, count),
                        size: content.size,
                    };
                    if initial && start > 0 {
                        effects.push(crate::timeline::file_preview::scroll_to_line(start));
                    }
                    if let Some(visible) = visible {
                        super::timeline::file_preview_visible(model, request, visible, effects);
                    }
                }
                viz_client::protocol::FileBody::Image {} => {
                    if let Some(bytes) = image_bytes {
                        preview.body = crate::model::FilePreviewBody::Image { size: content.size };
                        effects.push(Effect::DecodePreviewImage {
                            media_type: content.mime,
                            bytes,
                        });
                    } else {
                        preview.body = crate::model::FilePreviewBody::Error(
                            "Couldn’t download preview image".into(),
                        );
                    }
                }
                viz_client::protocol::FileBody::Binary { .. } => {
                    preview.body = crate::model::FilePreviewBody::Binary {
                        mime: content.mime,
                        size: content.size,
                    };
                }
            }
        }
        Err(error) => {
            preview.body = crate::model::FilePreviewBody::Error(error);
        }
    }
}

fn apply_thread_attachment_loaded(
    model: &mut Model,
    thread: ThreadId,
    id: String,
    preview_request: Option<u64>,
    result: Result<(String, Vec<u8>), String>,
    effects: &mut Vec<Effect>,
) {
    if let Some(req) = preview_request {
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
                    preview.body = crate::model::FilePreviewBody::Error(error);
                }
            }
        }
        return;
    }

    let env = model.active_env_key().to_owned();
    let next = model
        .connection
        .live
        .finish_media(thread, &id, model.selection.selected);
    match result {
        Ok((mime, bytes)) => {
            if let Some(open) = model.cache_mut().open_thread_existing_mut(thread) {
                open.media_slots
                    .entry(id.clone())
                    .or_default()
                    .set_ready(());
            }
            if mime.starts_with("image/") && !bytes.is_empty() {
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
    {
        effects.push(Effect::Server(ServerEffect::ReadAttachment {
            thread: next_thread,
            id: next_id,
            preview_request: None,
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
    effects: &mut Vec<Effect>,
) {
    if model.set_drafts(drafts) {
        effects.push(Effect::SyncEdit(
            crate::effects::EditSync::ReplaceDraftWithPills {
                text: model.composer.draft.text.clone(),
                pills: model.composer.draft.pills.clone(),
            },
        ));
    }
}
