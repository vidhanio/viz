//! Direct composer actions, draft editing, attachment ingestion, completions,
//! queued input editing, and submission RPCs on [`Desktop`].

use std::{mem, time::Duration};

use rune::{TextEdit, Tx};
use viz_client::{
    ContentClient, Error,
    protocol::{
        FileRoot, LaunchThread, Patch, Prompt, PromptRef, RemoveQueuedInput, RunId, SearchFiles,
        SendInput, SendMode, SteerQueuedInput, StopThread, ThreadId, UpdateQueuedInput,
    },
};

use crate::{
    app::Desktop,
    model::{
        AttachmentTarget, BuiltinCommand, CompletionChoice, CompletionKind, DraftAttachment,
        DraftCursor, Model, NewThread, PaneSwitch, Picker, TimelineItem, Transcript,
        completion_choice_at, completion_count, completion_model_choice, completion_token_at,
        matching_models,
        state::ActiveTarget,
        step_index,
        submission::{
            self, PendingSubmission, Submission, SubmissionKey, SubmissionOutcome, SubmissionTarget,
        },
    },
    platform::{AttachmentSource, LoadedAttachments},
    ui::NavKey,
};

/// Scroll list key of the composer completion popup.
pub const COMPLETION_LIST: &str = "composer-completion";

/// Guard interval in seconds preventing accidental double-click re-send right
/// after stopping a run.
const STOP_GUARD_SECS: f64 = 0.5;
/// Debounce delay before firing `@` file search RPCs while typing a query.
const FILE_DELAY: Duration = Duration::from_millis(35);

impl Desktop {
    pub fn composer_draft_changed(&mut self, tx: Option<&mut Tx>) {
        let was_draft = self.model.selection.new_thread().is_some();
        self.model.composer.draft_dirty |= self.model.composer.editing_queued.is_none();
        self.model.composer.history_cursor = None;
        self.model.composer.history_stash = None;
        if self.model.selection.selected().is_none()
            && self.model.selection.new_thread().is_none()
            && self.model.connected()
            && !self.widgets.draft.text.is_empty()
        {
            self.cancel_watch();
            let draft = NewThread::new(None);
            self.model.selection.target = ActiveTarget::Draft(Box::new(draft));
        }
        self.sync_open_draft();
        let is_draft = self.model.selection.new_thread().is_some();
        self.finish_mutation(tx, !was_draft && !is_draft);
    }

    pub fn composer_send_input(&mut self, tx: &mut Tx) {
        self.submit_composer_input(None, tx);
    }

    pub fn composer_queue_input(&mut self, tx: &mut Tx) {
        self.submit_composer_input(Some(SendMode::Queue), tx);
    }

    pub fn composer_abort(&mut self, tx: &mut Tx) {
        if self.model.connected()
            && self.model.busy()
            && let Some(id) = self.model.selection.selected()
        {
            self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                live.client
                    .request(&StopThread {
                        thread: id,
                        run: None,
                    })
                    .await
            });
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn composer_abort_at(&mut self, clock: f64, tx: &mut Tx) {
        if self
            .model
            .composer
            .stop_guard_until
            .is_some_and(|until| clock < until)
        {
            return;
        }
        if self.model.connected()
            && self.model.busy()
            && let Some(id) = self.model.selection.selected()
        {
            self.model.composer.stop_guard_until = Some(clock + STOP_GUARD_SECS);
            self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                live.client
                    .request(&StopThread {
                        thread: id,
                        run: None,
                    })
                    .await
            });
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn composer_start_attachments(&mut self, source: AttachmentSource, tx: &mut Tx) {
        if self.model.selection.selected().is_none()
            && self.model.selection.new_thread().is_none()
            && self.model.connected()
        {
            self.cancel_watch();
            let draft = NewThread::new(None);
            self.model.selection.target = ActiveTarget::Draft(Box::new(draft));
        }
        self.model.composer.drag_over = false;
        if let Some(target) = self
            .model
            .attachment_target()
            .filter(|target| !self.model.connection.live.attachment_reads.contains(target))
        {
            self.model.connection.live.attachment_reads.insert(target);
            let scope = self.model.connection.epoch;
            let spawned = self.spawn_blocking(
                move || crate::platform::load_attachments(source),
                move |desktop, tx, loaded| {
                    desktop.apply_attachments_loaded(scope, target, loaded, tx);
                },
            );
            if !spawned {
                self.model.connection.live.attachment_reads.remove(&target);
            }
        }
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn composer_remove_attachment(&mut self, index: usize, tx: &mut Tx) {
        if index >= self.model.composer.draft.attachments.len() {
            return;
        }
        let file = self.model.composer.draft.attachments.remove(index);
        if self.model.composer.lightbox == Some(index) {
            self.model.composer.lightbox = None;
        } else if let Some(open) = &mut self.model.composer.lightbox
            && *open > index
        {
            *open -= 1;
        }
        self.model.composer.draft_dirty |= self.model.composer.editing_queued.is_none();
        let mut draft = self.take_open_draft();
        let id = file.id.to_string();
        viz_client::core::codec::remove(
            &mut draft,
            |target| matches!(target, PromptRef::Attachment { id: target_id, .. } if *target_id == id),
        );
        let text = mem::take(&mut draft.text);
        let pills = mem::take(&mut draft.pills);
        self.model.composer.draft = draft;
        self.replace_draft_with_pills(&text, &pills);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn composer_insert_attachment_ref(&mut self, index: usize, tx: &mut Tx) {
        if let Some(file) = self.model.composer.draft.attachments.get(index) {
            let pill = file.pill();
            insert_draft_refs(&mut self.widgets.draft, vec![pill]);
            self.update_draft_outline();
            tx.focus("draft", false);
            self.composer_draft_changed(Some(tx));
        }
    }

    pub fn composer_set_drag_over(&mut self, over: bool, tx: &mut Tx) {
        self.model.composer.drag_over = over;
        self.finish_mutation(Some(tx), true);
    }

    pub fn composer_open_lightbox(&mut self, index: Option<usize>, tx: Option<&mut Tx>) {
        self.model.composer.lightbox = index;
        self.finish_mutation(tx, true);
    }

    pub fn composer_history_step(&mut self, up: bool, tx: &mut Tx) {
        let Some(thread) = self.model.selection.selected() else {
            return;
        };
        let entries = thread_prompt_history(&self.model, thread);
        if entries.is_empty() {
            return;
        }
        let last = entries.len() - 1;
        let next_idx = match (
            self.model.composer.history_cursor.map(|idx| idx.min(last)),
            up,
        ) {
            (None, true) => {
                let mut stash = self.model.composer.draft.clone();
                stash.text.clone_from(&self.widgets.draft.text);
                stash.pills.clone_from(&self.widgets.draft_outline.pills);
                self.model.composer.history_stash = Some(stash);
                Some(last)
            }
            (None, false) => return,
            (Some(idx), true) => Some(idx.saturating_sub(1)),
            (Some(idx), false) if idx < last => Some(idx + 1),
            (Some(_), false) => None,
        };
        self.model.composer.history_cursor = next_idx;
        if let Some(prompt) = next_idx.and_then(|idx| entries.get(idx)) {
            self.load_prompt(prompt);
        } else if let Some(mut stashed) = self.model.composer.history_stash.take() {
            let text = mem::take(&mut stashed.text);
            let pills = mem::take(&mut stashed.pills);
            self.model.composer.draft = stashed;
            self.model.composer.draft_dirty |= self.model.composer.editing_queued.is_none();
            self.replace_draft_with_pills(&text, &pills);
        }
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn composer_steer_queued(&mut self, run: RunId, tx: &mut Tx) {
        if self.model.connected()
            && let Some(thread) = self.model.selection.selected()
        {
            self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                live.client.request(&SteerQueuedInput { thread, run }).await
            });
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn composer_edit_queued(&mut self, run: RunId, tx: &mut Tx) {
        let Some(prompt) = self
            .model
            .thread_state()
            .and_then(|state| state.queue.iter().find(|item| item.run == run))
            .map(|queued| queued.prompt.clone())
        else {
            return;
        };
        if self
            .model
            .composer
            .editing_queued
            .as_ref()
            .is_some_and(|edit| edit.run == run)
        {
            return;
        }
        if let Some(mut edit) = self.model.composer.editing_queued.take() {
            let queued = self.take_open_draft();
            self.model.cache_mut().insert_queued_draft(edit.run, queued);
            let text = mem::take(&mut edit.ordinary.text);
            let pills = mem::take(&mut edit.ordinary.pills);
            self.model.composer.draft = edit.ordinary;
            self.replace_draft_with_pills(&text, &pills);
        }
        let mut draft = self
            .model
            .cache_mut()
            .queued_drafts
            .remove(&run)
            .unwrap_or_else(|| viz_client::core::codec::decode(&prompt));
        let ordinary = self.take_open_draft();
        let text = mem::take(&mut draft.text);
        let pills = mem::take(&mut draft.pills);
        self.model.composer.draft = draft;
        self.model.composer.editing_queued =
            Some(crate::model::composer_state::QueuedEdit { run, ordinary });
        self.model.composer.completion.reset();
        self.replace_draft_with_pills(&text, &pills);
        tx.focus("draft", false);
        self.finish_mutation(Some(tx), true);
    }

    pub fn composer_cancel_edit_queued(&mut self, tx: &mut Tx) {
        let Some(mut edit) = self.model.composer.editing_queued.take() else {
            return;
        };
        let text = mem::take(&mut edit.ordinary.text);
        let pills = mem::take(&mut edit.ordinary.pills);
        self.model.composer.draft = edit.ordinary;
        self.replace_draft_with_pills(&text, &pills);
        tx.focus("draft", false);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), true);
    }

    pub fn composer_remove_queued(&mut self, run: RunId, tx: &mut Tx) {
        if self
            .model
            .composer
            .editing_queued
            .as_ref()
            .is_some_and(|edit| edit.run == run)
        {
            self.composer_cancel_edit_queued(tx);
        }
        if self.model.connected()
            && let Some(thread) = self.model.selection.selected()
        {
            self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                live.client
                    .request(&RemoveQueuedInput { thread, run })
                    .await
            });
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn composer_toggle_queued_expanded(&mut self, tx: &mut Tx) {
        self.model.composer.queued_expanded = !self.model.composer.queued_expanded;
        self.finish_mutation(Some(tx), true);
    }

    pub fn composer_poll_completion(&mut self, clock: f64, cursor: &DraftCursor, tx: &mut Tx) {
        self.model.composer.draft_focused = cursor.focused;
        self.reconcile_completion_scope();
        if !self.model.connected() || self.model.composer.open_picker.is_some() {
            if self.model.composer.completion.token.is_some() {
                self.model.composer.completion.reset();
            }
            self.finish_mutation(Some(tx), true);
            return;
        }
        let Some(token) = completion_token_at(
            &self.widgets.draft.text,
            cursor,
            &self.widgets.draft_outline.pills,
        ) else {
            if self.model.composer.completion.token.is_some() {
                self.model.composer.completion.reset();
            }
            self.finish_mutation(Some(tx), true);
            return;
        };
        if !self.model.composer.completion.matches(&token) {
            let kind = token.kind;
            let query = token.query.clone();
            self.model.composer.completion.advance(token);
            if kind == CompletionKind::File
                && (self.model.selection.selected().is_some()
                    || self.model.project_path().is_some())
            {
                let immediate = query.is_empty() || self.model.composer.completion.files.is_none();
                if immediate {
                    self.dispatch_file_search(query);
                } else {
                    self.model.composer.completion.due = Some(clock + FILE_DELAY.as_secs_f64());
                    tx.wake_after(FILE_DELAY);
                }
            }
            self.finish_mutation(Some(tx), true);
            return;
        }
        if self
            .model
            .composer
            .completion
            .due
            .is_some_and(|due| clock >= due)
        {
            self.model.composer.completion.due = None;
            if token.kind == CompletionKind::File {
                self.dispatch_file_search(token.query);
            }
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn composer_completion_hover(&mut self, index: usize) {
        if self.model.composer.completion.highlighted != index {
            self.model.composer.completion.highlighted = index;
            self.model.composer.completion.thinking_index = None;
            self.finish_mutation(None, true);
        }
    }

    pub fn composer_completion_key(&mut self, key: NavKey, cursor: &DraftCursor, tx: &mut Tx) {
        if self.model.composer.completion.dismissed {
            return;
        }
        let Some(token) = completion_token_at(
            &self.widgets.draft.text,
            cursor,
            &self.widgets.draft_outline.pills,
        )
        .filter(|token| self.model.composer.completion.matches(token)) else {
            return;
        };
        let count = completion_count(&self.model, &token);
        match key {
            NavKey::Escape => {
                self.model.composer.completion.dismissed = true;
                self.model.composer.completion.due = None;
            }
            NavKey::Down | NavKey::Up => {
                let current = self.model.composer.completion.highlighted;
                if let Some(next) = step_index(Some(current), count, key == NavKey::Down) {
                    self.model.composer.completion.highlighted = next;
                    self.model.composer.completion.thinking_index = None;
                }
            }
            NavKey::Left | NavKey::Right if token.kind == CompletionKind::Model && count > 0 => {
                let list = matching_models(&self.model, &token.query);
                let index = self.model.composer.completion.highlighted.min(count - 1);
                if let Some(entry) = list.get(index)
                    && !entry.thinking_levels.is_empty()
                {
                    let slots = entry.thinking_levels.len() + 1;
                    let current_slot = entry
                        .effective_thinking(self.model.composer.completion.thinking_index)
                        .map_or(0, |level| level + 1);
                    let next_slot = if key == NavKey::Right {
                        (current_slot + 1) % slots
                    } else {
                        (current_slot + slots - 1) % slots
                    };
                    self.model.composer.completion.thinking_index = next_slot.checked_sub(1);
                }
            }
            NavKey::Enter | NavKey::Tab if count > 0 => {
                let index = self.model.composer.completion.highlighted.min(count - 1);
                self.composer_choose_completion(index, cursor, tx);
                return;
            }
            _ => {}
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn composer_choose_completion(&mut self, index: usize, cursor: &DraftCursor, tx: &mut Tx) {
        let Some(token) = completion_token_at(
            &self.widgets.draft.text,
            cursor,
            &self.widgets.draft_outline.pills,
        )
        .filter(|token| self.model.composer.completion.matches(token)) else {
            return;
        };
        let Some(choice) = completion_choice_at(&self.model, &token, index) else {
            return;
        };
        self.apply_completion_choice(&token, choice, tx);
    }

    pub fn composer_choose_completion_thinking(
        &mut self,
        index: usize,
        thinking: Option<usize>,
        cursor: &DraftCursor,
        tx: &mut Tx,
    ) {
        let Some(token) = completion_token_at(
            &self.widgets.draft.text,
            cursor,
            &self.widgets.draft_outline.pills,
        )
        .filter(|token| self.model.composer.completion.matches(token)) else {
            return;
        };
        let Some(choice) = completion_model_choice(&self.model, &token, index, thinking) else {
            return;
        };
        self.apply_completion_choice(&token, choice, tx);
    }

    pub fn composer_toggle_picker(&mut self, picker: Picker, tx: Option<&mut Tx>) {
        let blocked_draft = picker == Picker::HomeProject && self.model.launch_sending();
        if self.model.composer.open_picker == Some(picker) || blocked_draft {
            self.model.composer.open_picker = None;
        } else {
            self.model.composer.open_picker = Some(picker);
        }
        self.finish_mutation(tx, true);
    }

    pub fn composer_toggle_checkout_picker(
        &mut self,
        picker: Picker,
        project: String,
        tx: &mut Tx,
    ) {
        let blocked_draft = picker == Picker::DraftCheckout
            && (self.model.selection.new_thread().is_none() || self.model.launch_sending());
        if self.model.composer.open_picker == Some(picker) || blocked_draft {
            self.model.composer.open_picker = None;
        } else {
            self.model.composer.open_picker = Some(picker);
            self.load_project_checkouts(project);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn composer_close_picker(&mut self, tx: Option<&mut Tx>) {
        self.model.composer.open_picker = None;
        self.finish_mutation(tx, true);
    }

    pub(crate) fn reconcile_completion_scope(&mut self) {
        let root = self.model.selection.selected().map_or_else(
            || {
                self.model.project_path().map(|project| FileRoot::Project {
                    project: project.to_owned(),
                })
            },
            |thread| Some(FileRoot::Thread { thread }),
        );
        let completion = &mut self.model.composer.completion;
        if completion.root != root {
            completion.reset();
            completion.root = root;
        }
    }

    pub(crate) fn load_prompt(&mut self, prompt: &Prompt) {
        let mut decoded = viz_client::core::codec::decode(prompt);
        let text = mem::take(&mut decoded.text);
        let pills = mem::take(&mut decoded.pills);
        self.model.composer.draft = decoded;
        self.model.composer.draft_dirty |= self.model.composer.editing_queued.is_none();
        self.replace_draft_with_pills(&text, &pills);
    }

    pub(crate) fn end_history_recall(&mut self) {
        self.model.composer.history_cursor = None;
        self.model.composer.history_stash = None;
    }

    fn submit_composer_input(&mut self, explicit_mode: Option<SendMode>, tx: &mut Tx) {
        if !self.model.can_send(&self.widgets.draft.text) {
            return;
        }
        if self.model.composer.editing_queued.is_some() {
            self.submit_queued_edit(tx);
            return;
        }
        if self.model.selection.selected().is_none() && self.model.selection.new_thread().is_none()
        {
            self.cancel_watch();
            let draft = NewThread::new(None);
            self.model.selection.target = ActiveTarget::Draft(Box::new(draft));
        }
        self.model.composer.draft_dirty = true;
        let mut submitted = self.take_open_draft();
        let prompt = viz_client::core::codec::encode(&submitted);
        let environment = self.model.active_env_key().to_owned();
        let (target, request, fingerprint) = if let Some(thread) = self.model.selection.new_thread()
        {
            let harness = self
                .model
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
                prompt: Some(prompt),
                ..LaunchThread::default()
            };
            let identity = submission::fingerprint(&environment, &params);
            let target = SubmissionTarget::Launch(Box::new(thread.clone()));
            (target, Submission::Launch(Box::new(params)), identity)
        } else if let Some(thread) = self.model.selection.selected() {
            if submitted.attachments.is_empty() {
                self.model
                    .cache_mut()
                    .push_prompt_history(thread, prompt.clone());
            }
            let mode = if self.model.busy() {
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
        let attachments = submitted.attachments.clone();
        self.model.submissions.insert(
            key.clone(),
            PendingSubmission {
                target,
                draft: submitted,
            },
        );
        self.model.composer.completion.reset();
        self.model.composer.open_picker = None;
        self.model.composer.history_cursor = None;
        self.model.composer.history_stash = None;
        self.widgets.draft.clear();
        self.update_draft_outline();
        self.sync_open_draft();
        tx.scroll_to_bottom(self.model.timeline_page_key());
        self.spawn_submission(key, request, attachments, tx);
        self.finish_mutation(Some(tx), false);
    }

    fn spawn_submission(
        &mut self,
        key: SubmissionKey,
        request: Submission,
        attachments: Vec<DraftAttachment>,
        tx: &mut Tx,
    ) {
        let key_req = key.clone();
        let key_done = key.clone();
        let sent = self.spawn_rpc(
            move |live| async move {
                let result = async {
                    match request {
                        Submission::Launch(mut params) => {
                            params.request_id = Some(key_req.id.clone());
                            if let Some(prompt) = &mut params.prompt {
                                stage_into_prompt(&live.content, &attachments, prompt).await?;
                            }
                            live.client
                                .request(params.as_ref())
                                .await
                                .map(|reply| SubmissionOutcome::Created(reply.thread))
                        }
                        Submission::Send(mut input) => {
                            input.request_id = Some(key_req.id.clone());
                            stage_into_prompt(&live.content, &attachments, &mut input.prompt)
                                .await?;
                            live.client
                                .request(&input)
                                .await
                                .map(|_| SubmissionOutcome::Sent)
                        }
                    }
                }
                .await;
                match result {
                    Ok(outcome) => outcome,
                    Err(Error::Closed) => SubmissionOutcome::Unknown,
                    Err(
                        error @ Error::Rpc {
                            code:
                                viz_client::protocol::rpc::ErrorCode::INVALID_PARAMS
                                | viz_client::protocol::rpc::ErrorCode::NOT_FOUND
                                | viz_client::protocol::rpc::ErrorCode::UNAUTHORIZED
                                | viz_client::protocol::rpc::ErrorCode::METHOD_NOT_FOUND,
                            ..
                        },
                    ) => SubmissionOutcome::Rejected(error.to_string()),
                    Err(error) => {
                        tracing::warn!(%error, "submission outcome unknown");
                        SubmissionOutcome::Unknown
                    }
                }
            },
            move |desktop, tx, outcome| desktop.finish_submission_direct(key_done, outcome, tx),
        );
        if !sent {
            self.finish_submission_direct(key, SubmissionOutcome::Unknown, tx);
        }
    }

    fn finish_submission_direct(
        &mut self,
        key: SubmissionKey,
        outcome: SubmissionOutcome,
        tx: &mut Tx,
    ) {
        let Some(mut pending) = self.model.submissions.remove(&key) else {
            return;
        };
        match outcome {
            SubmissionOutcome::Created(thread) => {
                if let SubmissionTarget::Launch(draft) = pending.target {
                    self.write_draft(draft.id, None);
                    if self
                        .model
                        .selection
                        .new_thread()
                        .is_some_and(|open| open.id == draft.id)
                    {
                        self.model.selection.target = ActiveTarget::Thread(thread);
                        self.model.composer.draft_target = None;
                        self.model.composer.draft_dirty = true;
                        self.sync_open_draft();
                        self.model.selection.switch = PaneSwitch::Cut;
                        tx.animated();
                        let open = self.model.cache_mut().open_thread_mut(thread);
                        open.transcript = Transcript::default();
                        open.state = None;
                        open.loading = true;
                        open.history_request = None;
                        tx.focus("draft", false);
                        self.request_watch(thread, Some(tx));
                    }
                }
            }
            SubmissionOutcome::Sent => {}
            SubmissionOutcome::Rejected(detail) => {
                pending.draft.retry_submission = None;
                self.restore_submission_direct(key.environment, pending);
                self.show_toast(tx, "Request failed", Some(detail), crate::ui::Tone::Danger);
            }
            SubmissionOutcome::Unknown => {
                self.restore_submission_direct(key.environment, pending);
            }
        }
    }

    fn submit_queued_edit(&mut self, tx: &mut Tx) {
        let (Some(thread), Some(mut edit)) = (
            self.model.selection.selected(),
            self.model.composer.editing_queued.take(),
        ) else {
            return;
        };
        let draft = self.take_open_draft();
        let mut prompt = viz_client::core::codec::encode(&draft);
        let text = mem::take(&mut edit.ordinary.text);
        let pills = mem::take(&mut edit.ordinary.pills);
        self.model.composer.draft = edit.ordinary;
        self.model.composer.completion.reset();
        self.replace_draft_with_pills(&text, &pills);
        tx.focus("draft", false);
        let environment = self.model.active_env_key().to_owned();
        let run = edit.run;
        let attachments = draft.attachments.clone();
        let sent = self.spawn_rpc(
            move |live| async move {
                stage_into_prompt(&live.content, &attachments, &mut prompt).await?;
                live.client
                    .request(&UpdateQueuedInput {
                        thread,
                        run,
                        prompt: Some(prompt),
                        before: Patch::Keep,
                    })
                    .await
                    .map(drop)
            },
            move |desktop, tx, res| {
                if let Err(err) = res {
                    desktop
                        .model
                        .envs
                        .entry(environment)
                        .or_default()
                        .insert_queued_draft(run, draft);
                    desktop.show_toast(
                        tx,
                        "Couldn’t update queued input",
                        Some(err.to_string()),
                        crate::ui::Tone::Danger,
                    );
                }
            },
        );
        if !sent {
            self.show_toast(
                tx,
                "Couldn’t update queued input",
                Some("Server disconnected".into()),
                crate::ui::Tone::Danger,
            );
        }
        self.finish_mutation(Some(tx), true);
    }

    fn dispatch_file_search(&mut self, query: String) {
        let Some(root) = self.model.composer.completion.root.clone() else {
            return;
        };
        let request = self.model.ticket();
        self.model.composer.completion.request = Some(request);
        let _ = self.spawn_rpc(
            move |live| async move {
                live.client
                    .request(&SearchFiles {
                        root,
                        query,
                        limit: Some(40),
                    })
                    .await
                    .map(|reply| reply.files)
                    .map_err(|err| err.to_string())
            },
            move |desktop, _tx, result| {
                if desktop.model.composer.completion.request == Some(request) {
                    desktop.model.composer.completion.files_query = desktop
                        .model
                        .composer
                        .completion
                        .token
                        .as_ref()
                        .map(|token| token.query.clone());
                    desktop.model.composer.completion.files = Some(result);
                }
            },
        );
    }

    fn apply_completion_choice(
        &mut self,
        token: &crate::model::CompletionToken,
        choice: CompletionChoice,
        tx: &mut Tx,
    ) {
        let start = token.range.start;
        let end = token.range.end;
        let trailing = self.widgets.draft.text.get(end..).unwrap_or_default();
        let needs_space = !trailing.starts_with(char::is_whitespace);
        self.model.composer.completion.reset();
        match choice {
            CompletionChoice::Builtin(BuiltinCommand::Model) => {
                replace_draft_range(&mut self.widgets.draft, start, end, "");
                self.update_draft_outline();
                self.composer_draft_changed(Some(tx));
                self.model_picker_toggle(Some(tx));
            }
            CompletionChoice::Builtin(BuiltinCommand::New) => {
                replace_draft_range(&mut self.widgets.draft, start, end, "");
                self.update_draft_outline();
                self.model.composer.draft_dirty = true;
                self.sync_open_draft();
                let project = self.model.project().cloned();
                self.prepare_draft(NewThread::new(project.as_ref()), Some(tx));
            }
            CompletionChoice::Builtin(BuiltinCommand::Compact) => {
                if start == 0
                    && end == self.widgets.draft.text.len()
                    && self.model.selection.selected().is_some()
                    && !self.model.busy()
                {
                    self.widgets.draft.replace_text("/compact");
                    self.update_draft_outline();
                    self.submit_composer_input(None, tx);
                } else {
                    let mut insertion = "/compact".to_owned();
                    if needs_space {
                        insertion.push(' ');
                    }
                    replace_draft_range(&mut self.widgets.draft, start, end, &insertion);
                    self.update_draft_outline();
                    tx.focus("draft", false);
                    self.composer_draft_changed(Some(tx));
                }
            }
            CompletionChoice::SlashText(mut cmd) => {
                if needs_space {
                    cmd.push(' ');
                }
                replace_draft_range(&mut self.widgets.draft, start, end, &cmd);
                self.update_draft_outline();
                tx.focus("draft", false);
                self.composer_draft_changed(Some(tx));
            }
            CompletionChoice::Pill { target, label } => {
                insert_draft_pill(
                    &mut self.widgets.draft,
                    start,
                    end,
                    viz_client::core::PillRef::new(target).mark(),
                    &label,
                    needs_space,
                );
                self.update_draft_outline();
                tx.focus("draft", false);
                self.composer_draft_changed(Some(tx));
            }
        }
    }

    fn resolve_attachment_target_draft(
        &mut self,
        target: AttachmentTarget,
    ) -> Option<(bool, &mut crate::model::DraftData)> {
        let env = self.model.active_env_key().to_owned();
        match target {
            AttachmentTarget::Draft(id) => {
                if self
                    .model
                    .selection
                    .new_thread()
                    .is_some_and(|thread| thread.id == id)
                {
                    Some((true, &mut self.model.composer.draft))
                } else {
                    self.model
                        .cache_mut()
                        .launch_drafts
                        .iter_mut()
                        .find(|waiting| waiting.thread.id == id)
                        .map(|waiting| (false, &mut waiting.draft))
                }
            }
            AttachmentTarget::Thread(id) if self.model.selection.selected() == Some(id) => Some(
                self.model
                    .composer
                    .editing_queued
                    .as_mut()
                    .map_or((true, &mut self.model.composer.draft), |edit| {
                        (false, &mut edit.ordinary)
                    }),
            ),
            AttachmentTarget::Queued { thread, run }
                if self.model.selection.selected() == Some(thread)
                    && self
                        .model
                        .composer
                        .editing_queued
                        .as_ref()
                        .is_some_and(|edit| edit.run == run) =>
            {
                Some((true, &mut self.model.composer.draft))
            }
            AttachmentTarget::Queued { run, .. } => self
                .model
                .cache_mut()
                .queued_drafts
                .get_mut(&run)
                .map(|draft| (false, draft)),
            AttachmentTarget::Thread(id) => Some((
                false,
                self.model
                    .envs
                    .entry(env)
                    .or_default()
                    .drafts
                    .entry(id)
                    .or_default(),
            )),
        }
    }

    fn apply_attachments_loaded(
        &mut self,
        scope: u64,
        target: AttachmentTarget,
        loaded: LoadedAttachments,
        tx: &mut Tx,
    ) {
        if scope != self.model.connection.epoch
            || !self.model.connection.live.attachment_reads.remove(&target)
        {
            return;
        }
        let mut errors = loaded.errors;
        let mut inserted_active = None;
        if !loaded.attachments.is_empty()
            && let Some((is_active, draft)) = self.resolve_attachment_target_draft(target)
        {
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
                    .map(DraftAttachment::pill)
                    .collect::<Vec<_>>();
                if is_active {
                    inserted_active = Some(refs);
                } else {
                    viz_client::core::codec::append(draft, refs);
                }
            }
        }
        if let Some(refs) = inserted_active {
            tx.animated();
            insert_draft_refs(&mut self.widgets.draft, refs);
            self.update_draft_outline();
            self.composer_draft_changed(Some(tx));
        }
        if let AttachmentTarget::Draft(id) = target {
            self.model
                .cache_mut()
                .launch_drafts
                .retain(|waiting| waiting.thread.id != id || !waiting.draft.is_empty());
        }
        if !errors.is_empty() {
            self.show_toast(
                tx,
                "Couldn’t attach files",
                Some(errors.join("\n")),
                crate::ui::Tone::Danger,
            );
        }
    }
}

fn thread_prompt_history(model: &Model, thread: ThreadId) -> Vec<Prompt> {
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

async fn stage_into_prompt(
    content: &ContentClient,
    attachments: &[DraftAttachment],
    prompt: &mut Prompt,
) -> viz_client::Result<()> {
    for file in attachments {
        let local_id = file.id.to_string();
        let mut matching = prompt.refs.iter_mut().filter_map(|target| match target {
            PromptRef::Attachment { id, .. } if *id == local_id => Some(id),
            _ => None,
        });
        if let Some(first) = matching.next() {
            let info = content
                .stage_blob(&file.name, &file.mime, &file.bytes)
                .await?;
            let blob = info.reference.blob.to_string();
            first.clone_from(&blob);
            for id in matching {
                id.clone_from(&blob);
            }
        }
    }
    Ok(())
}

fn clamp_bounds(text: &str, start: usize, end: usize) -> (usize, usize) {
    let start = text.floor_char_boundary(start.min(text.len()));
    let end = text.floor_char_boundary(end.clamp(start, text.len()));
    (start, end)
}

fn replace_draft_range(draft: &mut TextEdit, start: usize, end: usize, insertion: &str) {
    let (start, end) = clamp_bounds(&draft.text, start, end);
    draft.set_selection(start, end);
    draft.insert(insertion);
    let focus = draft
        .text
        .floor_char_boundary(draft.focus.min(draft.text.len()));
    if !insertion.ends_with(' ')
        && let Some(separator) = draft.text.get(focus..).and_then(|s| s.chars().next())
    {
        draft.set_caret(focus + separator.len_utf8());
    }
}

fn insert_draft_refs(draft: &mut TextEdit, refs: Vec<(viz_client::core::PillRef, String)>) {
    let start = draft
        .text
        .floor_char_boundary(draft.anchor.min(draft.focus).min(draft.text.len()));
    let leading_space = draft
        .text
        .get(..start)
        .and_then(|s| s.chars().next_back())
        .is_some_and(|ch| !ch.is_whitespace());
    draft.undo_group(|edit| {
        if leading_space {
            edit.insert(" ");
        }
        for (reference, label) in refs {
            edit.insert_pill(reference.mark(), &label);
            let focus = edit
                .text
                .floor_char_boundary(edit.focus.min(edit.text.len()));
            if let Some(separator) = edit
                .text
                .get(focus..)
                .and_then(|s| s.chars().next())
                .filter(|ch| ch.is_whitespace())
            {
                edit.set_caret(focus + separator.len_utf8());
            } else {
                edit.insert(" ");
            }
        }
    });
}

fn insert_draft_pill(
    draft: &mut TextEdit,
    start: usize,
    end: usize,
    id: String,
    label: &str,
    trailing_space: bool,
) {
    let (start, end) = clamp_bounds(&draft.text, start, end);
    draft.undo_group(|edit| {
        edit.replace_with_pill(start..end, id, label);
        let focus = edit
            .text
            .floor_char_boundary(edit.focus.min(edit.text.len()));
        if trailing_space {
            edit.insert(" ");
        } else if let Some(separator) = edit.text.get(focus..).and_then(|s| s.chars().next()) {
            edit.set_caret(focus + separator.len_utf8());
        }
    });
}
