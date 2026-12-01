//! Direct selection, navigation, draft management, Home picker, thread
//! mutation, and environment-switching actions on [`Desktop`].

use std::mem;

use rune::Tx;
use viz_client::protocol::{
    Draft, DraftId, DraftTarget, MoveThread, Patch, ThreadId, TriageAction, TriageThread,
    UpdateThread, WorktreeTarget,
};

use super::Desktop;
use crate::{
    model::{
        DraftData, LaunchDraft, NewThread, PaneSwitch, Picker, SessionId, Status,
        draft_branch_options,
        drafts::{is_blank, launch_of, thread_draft, wire_prompt},
        home_project_options,
        state::{ActiveTarget, ThreadWatch, WatchPhase},
        step_index,
        submission::{PendingSubmission, SubmissionTarget},
        time::now_ms,
    },
    ui::NavKey,
};

/// Element key of the Home hero Project Picker search input.
pub const HOME_PROJECT_SEARCH: &str = "home-project-search";
/// Element key of the Home context strip branch picker search input.
pub const DRAFT_BRANCH_SEARCH: &str = "draft-branch-search";
/// Scroll list key of the Home hero Project Picker combobox.
pub const HOME_PROJECT_LIST: &str = "home-project-list";
/// Scroll list key of the Home context strip branch picker combobox.
pub const DRAFT_BRANCH_LIST: &str = "draft-branch-list";

impl Desktop {
    /// Whether the active composer editor (text, pills, or local attachments)
    /// has no content.
    #[must_use]
    pub(crate) const fn draft_is_empty(&self) -> bool {
        self.widgets.draft.text.is_empty()
            && self.widgets.draft_outline.pills.is_empty()
            && self.model.composer.draft.attachments.is_empty()
    }

    /// Captures and clears the open composer draft into a standalone
    /// [`DraftData`].
    pub(crate) fn take_open_draft(&mut self) -> DraftData {
        let mut draft = mem::take(&mut self.model.composer.draft);
        draft.text.clone_from(&self.widgets.draft.text);
        draft.pills.clone_from(&self.widgets.draft_outline.pills);
        draft
    }

    /// Opens `thread`, recording the previous selection in back history.
    pub fn select_thread(&mut self, thread: ThreadId, tx: Option<&mut Tx>) {
        if let Some(current) = self
            .model
            .selection
            .selected()
            .filter(|current| *current != thread)
        {
            self.model.selection.back.push(current);
            self.model.selection.forward.clear();
        }
        self.open_thread(thread, tx);
    }

    /// Navigates to the previous live thread in history.
    pub fn go_back(&mut self, tx: &mut Tx) {
        self.travel_history(true, tx);
    }

    /// Navigates to the next live thread in history.
    pub fn go_forward(&mut self, tx: &mut Tx) {
        self.travel_history(false, tx);
    }

    fn travel_history(&mut self, back: bool, tx: &mut Tx) {
        let mut next = None;
        loop {
            let candidate = if back {
                self.model.selection.back.pop()
            } else {
                self.model.selection.forward.pop()
            };
            let Some(candidate) = candidate else {
                break;
            };
            if self.model.summary(candidate).is_some() {
                next = Some(candidate);
                break;
            }
        }
        let Some(next) = next else {
            return;
        };
        let current = self
            .model
            .selection
            .watch
            .requested()
            .map(|watch| watch.thread)
            .or_else(|| self.model.selection.selected())
            .filter(|current| *current != next);
        if let Some(current) = current {
            if back {
                self.model.selection.forward.push(current);
            } else {
                self.model.selection.back.push(current);
            }
        }
        self.open_thread(next, Some(tx));
    }

    /// Watches and opens `thread`, clearing notifications and marking it read
    /// when needed.
    pub fn open_thread(&mut self, thread: ThreadId, mut tx: Option<&mut Tx>) {
        self.model.git.popup = None;
        self.request_watch(thread, tx.as_deref_mut());
        if let Some(tx) = tx.as_deref_mut() {
            tx.focus("draft", false);
        }
        if self.model.connected()
            && self
                .model
                .summary(thread)
                .is_some_and(|summary| summary.lifecycle.unread)
        {
            self.spawn_rpc_toast(
                "Request failed",
                tx.as_deref_mut(),
                move |live| async move {
                    live.client
                        .request(&TriageThread {
                            thread,
                            action: TriageAction::MarkRead,
                        })
                        .await
                },
            );
        }
        self.finish_mutation(tx, false);
    }

    pub(crate) fn request_watch(&mut self, thread: ThreadId, tx: Option<&mut Tx>) {
        if self.model.selection.watch.requested().map_or_else(
            || {
                self.model
                    .selection
                    .watch
                    .live()
                    .is_some_and(|watch| watch.thread == thread)
            },
            |watch| watch.thread == thread,
        ) {
            return;
        }
        self.model.selection.fork_request = None;
        self.model.selection.fork_prompt = None;
        let generation = self.model.ticket();
        if self.model.connected() {
            self.model
                .selection
                .watch
                .begin(ThreadWatch { thread, generation });
        } else {
            self.show_thread(thread, false, tx);
        }
        if let Some(session) = self.session() {
            session.watch_thread(thread, generation);
        }
    }

    /// Switches visible selection to `thread`, swapping saved drafts and
    /// setting loading state until its transcript view arrives.
    pub(crate) fn show_thread(&mut self, thread: ThreadId, cut: bool, tx: Option<&mut Tx>) {
        if self.model.selection.selected() == Some(thread) {
            return;
        }
        crate::platform::clear_thread_notification(thread);
        self.model.selection.switch = if cut {
            PaneSwitch::Cut
        } else if self.model.selection.new_thread().is_some() || crate::home::is_active(&self.model)
        {
            PaneSwitch::Fade
        } else {
            self.model
                .selection
                .selected()
                .map_or(PaneSwitch::Cut, |from| {
                    self.model.switch_direction(from, thread)
                })
        };
        if self.model.selection.switch != PaneSwitch::Cut
            && let Some(tx) = tx
        {
            tx.animated();
        }
        self.leave_draft();
        if self
            .model
            .palette
            .message_jump
            .is_some_and(|(target, _)| target != thread)
        {
            self.model.palette.message_jump = None;
        }
        self.model.selection.target = ActiveTarget::Thread(thread);
        let mut restored = self
            .model
            .cache_mut()
            .drafts
            .remove(&thread)
            .unwrap_or_default();
        let text = mem::take(&mut restored.text);
        let pills = mem::take(&mut restored.pills);
        self.model.composer.draft = restored;
        self.replace_draft_with_pills(&text, &pills);
        self.entered_draft();
        reset_active_view(&mut self.model);
        if self.model.cache().open_thread(thread).is_none() {
            self.model.cache_mut().open_thread_mut(thread).loading = true;
        } else if let Some(open) = self.model.cache_mut().open_thread_existing_mut(thread) {
            open.media_slots.clear();
        }
    }

    pub(crate) fn cancel_watch(&mut self) {
        self.model.selection.fork_request = None;
        self.model.selection.fork_prompt = None;
        self.model.selection.watch = WatchPhase::Closed;
        if let Some(session) = self.session() {
            session.unwatch_thread();
        }
    }

    pub(crate) fn clear_selection(&mut self) {
        self.model.selection.fork_request = None;
        self.model.selection.fork_prompt = None;
        self.model.selection.watch = WatchPhase::Closed;
        let had_text =
            !self.widgets.draft.text.is_empty() || self.model.composer.editing_queued.is_some();
        self.leave_draft();
        reset_active_view(&mut self.model);
        if had_text {
            self.widgets.draft.clear();
            self.update_draft_outline();
        }
    }

    pub(crate) fn prepare_draft(&mut self, thread: NewThread, mut tx: Option<&mut Tx>) {
        if !self.model.connected() {
            return;
        }
        self.load_harnesses();
        self.model.selection.switch = PaneSwitch::Fade;
        self.clear_selection();
        if let Some(session) = self.session() {
            session.unwatch_thread();
        }
        self.model.selection.target = ActiveTarget::Draft(Box::new(thread));
        if let Some(tx) = tx.as_deref_mut() {
            tx.focus("draft", false);
        }
        self.finish_mutation(tx, false);
    }

    /// Reopens a waiting unlaunched thread's draft in the composer.
    pub fn open_draft(&mut self, id: DraftId, tx: &mut Tx) {
        let Some(index) = self
            .model
            .cache()
            .launch_drafts
            .iter()
            .position(|waiting| waiting.thread.id == id)
        else {
            return;
        };
        let LaunchDraft {
            thread, mut draft, ..
        } = self.model.cache_mut().launch_drafts.remove(index);
        self.model.selection.switch = PaneSwitch::Fade;
        self.clear_selection();
        if let Some(session) = self.session() {
            session.unwatch_thread();
        }
        self.load_harnesses();
        let text = mem::take(&mut draft.text);
        let pills = mem::take(&mut draft.pills);
        self.replace_draft_with_pills(&text, &pills);
        self.model.selection.target = ActiveTarget::Draft(Box::new(thread));
        self.model.composer.draft = draft;
        self.entered_draft();
        tx.focus("draft", false);
        self.finish_mutation(Some(tx), false);
    }

    /// Throws away a draft, open or waiting.
    pub fn discard_draft(&mut self, id: DraftId, tx: &mut Tx) {
        if self
            .model
            .selection
            .new_thread()
            .is_some_and(|thread| thread.id == id)
        {
            self.model.selection.target = ActiveTarget::Home;
            self.model.composer.draft_target = None;
            self.model.composer.draft_dirty = false;
            self.clear_selection();
        } else {
            self.model
                .cache_mut()
                .launch_drafts
                .retain(|waiting| waiting.thread.id != id);
        }
        self.write_draft(id, None);
        self.finish_mutation(Some(tx), false);
    }

    /// Puts the open draft away: flushes it, then parks the selected thread's
    /// composer text or the unlaunched thread in the cache.
    pub(crate) fn leave_draft(&mut self) {
        if let Some(mut edit) = self.model.composer.editing_queued.take() {
            let queued = self.take_open_draft();
            self.model.cache_mut().insert_queued_draft(edit.run, queued);
            let text = mem::take(&mut edit.ordinary.text);
            let pills = mem::take(&mut edit.ordinary.pills);
            self.model.composer.draft = edit.ordinary;
            self.replace_draft_with_pills(&text, &pills);
        }
        if self.model.launch_sending()
            && !self.draft_is_empty()
            && let Some(draft) = self.model.selection.new_thread_mut()
        {
            draft.id = DraftId::new();
            self.model.composer.draft_target = None;
            self.model.composer.draft_dirty = true;
        }
        self.sync_open_draft();
        self.model.composer.draft_target = None;
        self.model.composer.draft_dirty = false;
        let draft = self.take_open_draft();
        match mem::take(&mut self.model.selection.target) {
            ActiveTarget::Draft(thread)
                if !draft.is_empty()
                    || self
                        .model
                        .connection
                        .live
                        .attachment_reads
                        .contains(&crate::model::AttachmentTarget::Draft(thread.id)) =>
            {
                self.model.cache_mut().launch_drafts.push(LaunchDraft {
                    thread: *thread,
                    draft,
                });
            }
            ActiveTarget::Thread(thread) => {
                if draft.is_empty() {
                    self.model.cache_mut().drafts.remove(&thread);
                } else {
                    self.model.cache_mut().drafts.insert(thread, draft);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn entered_draft(&mut self) {
        self.model.composer.draft_dirty = false;
        self.model.composer.draft_target = (!self.draft_is_empty())
            .then(|| self.model.open_draft_target())
            .flatten();
    }

    pub(crate) fn save_draft_prompt(
        &mut self,
        id: DraftId,
        target: DraftTarget,
        prompt: viz_client::protocol::Prompt,
    ) {
        if is_blank(&prompt) {
            return;
        }
        self.write_draft(
            id,
            Some(Draft {
                id,
                target,
                prompt,
                updated_at: now_ms(),
            }),
        );
    }

    pub(crate) fn recover_submissions_direct(&mut self) {
        for (key, pending) in mem::take(&mut self.model.submissions) {
            self.restore_submission_direct(key.environment, pending);
        }
    }

    pub(crate) fn restore_submission_direct(
        &mut self,
        environment: String,
        pending: PendingSubmission,
    ) {
        let active = self.model.active_env_key() == environment;
        match pending.target {
            SubmissionTarget::Launch(thread) => {
                if active
                    && self
                        .model
                        .selection
                        .new_thread()
                        .is_some_and(|open| open.id == thread.id)
                {
                    self.restore_active_draft_direct(pending.draft);
                } else {
                    if active {
                        let target = DraftTarget::Launch(Box::new(launch_of(&thread)));
                        let prompt = wire_prompt(&pending.draft);
                        self.save_draft_prompt(thread.id, target, prompt);
                    }
                    self.model
                        .envs
                        .entry(environment)
                        .or_default()
                        .launch_drafts
                        .push(LaunchDraft {
                            thread: *thread,
                            draft: pending.draft,
                        });
                }
            }
            SubmissionTarget::Thread(thread)
                if active && self.model.selection.selected() == Some(thread) =>
            {
                self.restore_active_draft_direct(pending.draft);
            }
            SubmissionTarget::Thread(thread) => {
                let saved = self
                    .model
                    .envs
                    .entry(environment)
                    .or_default()
                    .drafts
                    .entry(thread)
                    .or_default();
                prepend_draft(saved, pending.draft);
                if active {
                    let prompt = wire_prompt(saved);
                    self.save_draft_prompt(
                        thread_draft(thread),
                        DraftTarget::Thread { thread },
                        prompt,
                    );
                }
            }
        }
    }

    pub(crate) fn restore_active_draft_direct(&mut self, recovered: DraftData) {
        if self.model.composer.editing_queued.is_some() {
            if let Some(thread) = self.model.selection.selected() {
                let saved = self.model.cache_mut().drafts.entry(thread).or_default();
                prepend_draft(saved, recovered);
                let prompt = wire_prompt(saved);
                self.save_draft_prompt(
                    thread_draft(thread),
                    DraftTarget::Thread { thread },
                    prompt,
                );
            }
            return;
        }
        let mut current = self.take_open_draft();
        prepend_draft(&mut current, recovered);
        let text = mem::take(&mut current.text);
        let pills = mem::take(&mut current.pills);
        self.model.composer.draft = current;
        self.model.composer.draft_dirty = true;
        self.replace_draft_with_pills(&text, &pills);
        self.sync_open_draft();
    }

    /// Switches to another environment and optionally opens `thread` there.
    pub fn open_in_environment(
        &mut self,
        environment: String,
        thread: Option<ThreadId>,
        tx: Option<&mut Tx>,
    ) {
        self.model.sidebar.env_menu = false;
        if self.model.connection.environment.as_deref() == Some(environment.as_str()) {
            if let Some(thread) = thread {
                self.select_thread(thread, tx);
            } else {
                self.finish_mutation(tx, false);
            }
            return;
        }
        self.recover_submissions_direct();
        self.leave_draft();
        self.model.connection.reset_session(SessionId(0));
        self.model.connection.status = Status::Connecting;
        self.model.connection.environment = Some(environment.clone());
        self.model.connection.epoch = self.model.connection.epoch.wrapping_add(1);
        self.model.selection.switch = PaneSwitch::Cut;
        self.model.selection.watch = WatchPhase::Closed;
        self.model.selection.back.clear();
        self.model.selection.forward.clear();
        self.model.cache_mut().edits.clear();
        self.model.cache_mut().clear_server_data();
        self.model.timeline.file_preview = None;
        self.model.sidebar.dismiss_overlays();
        self.model.palette = crate::model::PaletteState::default();
        reset_active_view(&mut self.model);
        self.widgets.preview_image = None;
        self.widgets.draft.clear();
        self.update_draft_outline();
        self.widgets.palette_query.clear();
        if let Some(session) = self.session() {
            session.switch_environment(environment, thread);
        }
        self.finish_mutation(tx, false);
    }

    /// Retries connecting to the server immediately.
    pub fn reconnect(&mut self, tx: &mut Tx) {
        self.model.connection.status = Status::Connecting;
        if let Some(session) = self.session() {
            session.reconnect();
        }
        self.finish_mutation(Some(tx), false);
    }

    /// Moves an idle thread to another Git worktree.
    pub fn move_thread(&mut self, thread: ThreadId, worktree: WorktreeTarget, tx: &mut Tx) {
        self.model.composer.open_picker = None;
        self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
            live.client.request(&MoveThread { thread, worktree }).await
        });
        self.finish_mutation(Some(tx), true);
    }

    /// Applies an optimistic thread title update and commits it via
    /// `thread.update`.
    pub(crate) fn update_thread_title(&mut self, thread: ThreadId, title: String, tx: &mut Tx) {
        let op_id = self.optimistic_thread_edit(thread, |summary| {
            summary.title.clone_from(&title);
        });
        let params = UpdateThread {
            thread,
            title: Some(title),
            project: Patch::Keep,
        };
        self.spawn_thread_mutation(op_id, params, tx);
    }

    /// Applies an optimistic thread project update and commits it via
    /// `thread.update`.
    pub(crate) fn update_thread_project(
        &mut self,
        thread: ThreadId,
        project: Option<String>,
        tx: &mut Tx,
    ) {
        let op_id = self.optimistic_thread_edit(thread, |summary| {
            summary.project.clone_from(&project);
        });
        let params = UpdateThread {
            thread,
            title: None,
            project: project.map_or(Patch::Clear, Patch::Set),
        };
        self.spawn_thread_mutation(op_id, params, tx);
    }

    fn optimistic_thread_edit(
        &mut self,
        thread: ThreadId,
        mutate: impl FnOnce(&mut viz_client::protocol::ThreadSummary),
    ) -> Option<crate::model::Ticket> {
        let mut summary = self.model.summary(thread).cloned()?;
        mutate(&mut summary);
        let ticket = self.model.ticket();
        self.model
            .cache_mut()
            .edits
            .threads
            .insert(thread, viz_client::core::PendingEdit::new(ticket, summary));
        Some(ticket)
    }

    fn spawn_thread_mutation(
        &mut self,
        op_id: Option<crate::model::Ticket>,
        params: UpdateThread,
        tx: &mut Tx,
    ) {
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request_revisioned(&params).await },
            move |desktop, tx, res| match res {
                Ok(reply) => {
                    if let Some(op_id) = op_id {
                        let cache = desktop.model.cache_mut();
                        cache.edits.acknowledge(op_id, reply.rev, cache.rev);
                    }
                }
                Err(viz_client::Error::Closed) => {}
                Err(err) => {
                    if let Some(op_id) = op_id {
                        desktop.model.cache_mut().edits.finish(op_id);
                    }
                    desktop.show_toast(
                        tx,
                        "Request failed",
                        Some(err.to_string()),
                        crate::ui::Tone::Danger,
                    );
                }
            },
        );
        if !sent {
            if let Some(op_id) = op_id {
                self.model.cache_mut().edits.finish(op_id);
            }
            self.show_toast(
                tx,
                "Offline",
                Some("Server disconnected".into()),
                crate::ui::Tone::Warning,
            );
        }
    }

    // --- Home hero Project Picker & Draft Branch Picker ---

    pub fn toggle_home_project_picker(&mut self, tx: &mut Tx) {
        let blocked = self.model.launch_sending();
        if self.model.composer.open_picker == Some(Picker::HomeProject) || blocked {
            self.close_home_project_picker(Some(tx));
        } else {
            self.model.composer.open_picker = Some(Picker::HomeProject);
            self.model.composer.home_project.query.clear();
            self.model.composer.home_project.highlighted = 0;
            self.widgets.home_project_query.clear();
            tx.focus_when_shown(HOME_PROJECT_SEARCH, false);
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn close_home_project_picker(&mut self, tx: Option<&mut Tx>) {
        if self.model.composer.open_picker == Some(Picker::HomeProject) {
            self.model.composer.open_picker = None;
        }
        self.model.composer.home_project.query.clear();
        self.model.composer.home_project.highlighted = 0;
        self.widgets.home_project_query.clear();
        self.finish_mutation(tx, true);
    }

    pub fn home_project_query_changed(&mut self, query: String, tx: &mut Tx) {
        self.model.composer.home_project.query = query;
        self.model.composer.home_project.highlighted = 0;
        self.finish_mutation(Some(tx), true);
    }

    pub fn home_project_hover(&mut self, index: usize) {
        self.model.composer.home_project.highlighted = index;
        self.finish_mutation(None, true);
    }

    pub fn home_project_key(&mut self, key: NavKey, tx: &mut Tx) {
        let options = home_project_options(&self.model);
        match key {
            NavKey::Escape => {
                self.close_home_project_picker(Some(tx));
                tx.focus("draft", false);
            }
            NavKey::Down | NavKey::Up => {
                let current = Some(self.model.composer.home_project.highlighted);
                if let Some(next) = step_index(current, options.len(), key == NavKey::Down) {
                    self.model.composer.home_project.highlighted = next;
                    self.finish_mutation(Some(tx), true);
                }
            }
            NavKey::Enter => {
                let idx = self
                    .model
                    .composer
                    .home_project
                    .highlighted
                    .min(options.len().saturating_sub(1));
                if let Some(option) = options.get(idx) {
                    let path = option.path();
                    self.choose_draft_project(path.as_deref(), tx);
                }
            }
            NavKey::Left | NavKey::Right | NavKey::Tab => {}
        }
    }

    pub fn choose_draft_project(&mut self, path: Option<&str>, tx: &mut Tx) {
        self.model.composer.open_picker = None;
        self.model.composer.home_project.query.clear();
        self.model.composer.home_project.highlighted = 0;
        self.widgets.home_project_query.clear();
        let project = path.and_then(|p| self.model.cache().project(p)).cloned();
        if let Some(thread) = self.model.editable_launch() {
            thread.set_project(project.as_ref());
        } else if self.model.selection.selected().is_none() && self.model.connected() {
            self.cancel_watch();
            let draft = NewThread::new(project.as_ref());
            self.model.selection.target = ActiveTarget::Draft(Box::new(draft));
        }
        if let Some(project) = project.filter(|project| project.git) {
            self.load_project_checkouts(project.path);
        }
        tx.focus("draft", false);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn start_without_project(&mut self, tx: &mut Tx) {
        self.model.composer.open_picker = None;
        self.model.composer.home_project.query.clear();
        self.model.composer.home_project.highlighted = 0;
        self.widgets.home_project_query.clear();
        if let Some(thread) = self.model.editable_launch() {
            thread.set_project(None);
            tx.focus("draft", false);
            self.sync_open_draft();
            self.finish_mutation(Some(tx), false);
        } else if self.model.connected() {
            let draft = NewThread::new(None);
            self.prepare_draft(draft, Some(tx));
        } else {
            tx.focus("draft", false);
            self.finish_mutation(Some(tx), false);
        }
    }

    pub fn choose_draft_worktree(&mut self, target: WorktreeTarget, tx: &mut Tx) {
        self.model.composer.open_picker = None;
        if let Some(draft) = self.model.ensure_editable_launch() {
            draft.worktree = (target != WorktreeTarget::Local).then_some(target);
        }
        tx.focus("draft", false);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn toggle_draft_remote_base(&mut self, tx: &mut Tx) {
        let project_path = self
            .model
            .selection
            .new_thread()
            .and_then(|draft| draft.project.clone());
        let project_branch = project_path
            .as_deref()
            .and_then(|path| self.model.cache().project(path))
            .and_then(|project| project.branch.clone());
        let branches = project_path
            .as_deref()
            .and_then(|path| self.model.checkouts(path))
            .map(|checkouts| checkouts.branches.clone())
            .unwrap_or_default();
        let Some(draft) = self.model.editable_launch() else {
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
                    self.show_toast(
                        tx,
                        format!("No remote branch for {current}"),
                        Some("Choose a branch with a remote tracking ref.".into()),
                        crate::ui::Tone::Neutral,
                    );
                    self.sync_open_draft();
                    self.finish_mutation(Some(tx), false);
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
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn toggle_draft_branch_picker(&mut self, project: String, tx: &mut Tx) {
        let blocked = self.model.launch_sending();
        if self.model.composer.open_picker == Some(Picker::DraftBranch) || blocked {
            self.model.composer.open_picker = None;
            self.model.composer.draft_branch.query.clear();
            self.model.composer.draft_branch.highlighted = 0;
            self.widgets.draft_branch_query.clear();
        } else {
            self.model.composer.open_picker = Some(Picker::DraftBranch);
            self.model.composer.draft_branch.query.clear();
            self.model.composer.draft_branch.highlighted = 0;
            self.widgets.draft_branch_query.clear();
            self.load_project_checkouts(project);
            tx.focus_when_shown(DRAFT_BRANCH_SEARCH, false);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn draft_branch_query_changed(&mut self, query: String, tx: &mut Tx) {
        self.model.composer.draft_branch.query = query;
        self.model.composer.draft_branch.highlighted = 0;
        self.finish_mutation(Some(tx), true);
    }

    pub fn draft_branch_hover(&mut self, index: usize) {
        self.model.composer.draft_branch.highlighted = index;
        self.finish_mutation(None, true);
    }

    pub fn draft_branch_key(&mut self, key: NavKey, tx: &mut Tx) {
        let Some(project) = self.model.project().cloned() else {
            return;
        };
        let branches = draft_branch_options(&self.model, &project);
        match key {
            NavKey::Escape => {
                self.model.composer.open_picker = None;
                self.model.composer.draft_branch.query.clear();
                self.model.composer.draft_branch.highlighted = 0;
                self.widgets.draft_branch_query.clear();
                tx.focus("draft", false);
                self.finish_mutation(Some(tx), true);
            }
            NavKey::Down | NavKey::Up => {
                let current = Some(self.model.composer.draft_branch.highlighted);
                if let Some(next) = step_index(current, branches.len(), key == NavKey::Down) {
                    self.model.composer.draft_branch.highlighted = next;
                    self.finish_mutation(Some(tx), true);
                }
            }
            NavKey::Enter => {
                let idx = self
                    .model
                    .composer
                    .draft_branch
                    .highlighted
                    .min(branches.len().saturating_sub(1));
                if let Some(branch) = branches.get(idx) {
                    let name = branch.name.clone();
                    let upstream = branch.upstream.clone();
                    self.choose_draft_branch(name, upstream.as_deref(), tx);
                }
            }
            NavKey::Left | NavKey::Right | NavKey::Tab => {}
        }
    }

    pub fn choose_draft_branch(&mut self, name: String, upstream: Option<&str>, tx: &mut Tx) {
        self.model.composer.open_picker = None;
        self.model.composer.draft_branch.query.clear();
        self.model.composer.draft_branch.highlighted = 0;
        self.widgets.draft_branch_query.clear();
        let branches = self
            .model
            .selection
            .new_thread()
            .and_then(|draft| draft.project.as_deref())
            .and_then(|path| self.model.checkouts(path))
            .map(|checkouts| checkouts.branches.clone())
            .unwrap_or_default();
        let mut toast = None;
        if let Some(draft) = self.model.editable_launch() {
            let base = if draft.remote_base {
                if let Some(remote) =
                    crate::model::git::remote_branch_counterpart(&name, upstream, &branches)
                {
                    remote
                } else {
                    draft.remote_base = false;
                    toast = Some(format!("No remote branch for {name}"));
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
        if let Some(title) = toast {
            self.show_toast(
                tx,
                title,
                Some("Using the local branch as the base.".into()),
                crate::ui::Tone::Neutral,
            );
        }
        tx.focus("draft", false);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }
}

pub fn reset_active_view(model: &mut crate::model::Model) {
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

pub fn prepend_draft(current: &mut DraftData, mut recovered: DraftData) {
    if current.is_empty() {
        *current = recovered;
        return;
    }
    if recovered.is_empty() {
        return;
    }
    let sep = if recovered.text.is_empty() || current.text.is_empty() {
        ""
    } else {
        "\n\n"
    };
    let shift = recovered.text.len() + sep.len();
    for pill in &mut current.pills {
        pill.range.start += shift;
        pill.range.end += shift;
    }
    recovered.text.push_str(sep);
    recovered.text.push_str(&current.text);
    recovered.pills.append(&mut current.pills);
    recovered.attachments.append(&mut current.attachments);
    recovered.retry_submission = recovered
        .retry_submission
        .or_else(|| current.retry_submission.take());
    *current = recovered;
}
