//! Direct handling of [`viz_client::SessionEvent`] and workspace/thread state
//! synchronization on [`Desktop`].

use rune::Tx;
use viz_client::{
    Change, SessionEvent,
    catalog::{CatalogEffect, Choices, Request},
    core::{
        Effect, GitEffect, Msg, Target,
        directory::{DirectoryEffect, Job, Request as DirectoryRequest},
    },
    draft::{DraftEffect, DraftMsg},
    protocol::{LiveDelta, ThreadChange, ThreadId, ThreadState, ThreadStatus, ThreadSummary},
    session::WatchRequest,
};

use super::Desktop;
use crate::state::{PaneSwitch, requests::pending_ids, thread_title};

impl Desktop {
    /// Handles a sequenced event emitted by [`viz_client::SessionHandle`].
    pub fn on_session_event(&mut self, event: SessionEvent, tx: &mut Tx) {
        self.handle_session_event(event, Some(tx));
    }

    pub(crate) fn handle_session_event(&mut self, event: SessionEvent, tx: Option<&mut Tx>) {
        self.update_core(Msg::Session(Box::new(event)), tx);
    }

    pub(crate) fn update_core(&mut self, msg: Msg, mut tx: Option<&mut Tx>) {
        let previous = self.model.active_env_key().to_owned();
        let effects = self.model.core.update(msg);
        if self.model.active_env_key() != previous {
            self.model.swap_environment_view(&previous);
        }
        for effect in effects {
            self.apply_effect(effect, tx.as_deref_mut());
        }
    }

    pub(crate) fn apply_effect(&mut self, effect: Effect, mut tx: Option<&mut Tx>) {
        match effect {
            Effect::Endpoint => self.finish_mutation(tx, true),
            Effect::Finished(thread) => self.notify_thread_finished(&thread),
            Effect::Lost {
                error,
                was_connected,
            } => self.lost(was_connected.then_some(error), tx),
            Effect::Fatal(_) => self.lost(None, tx),
            Effect::Connected => self.handle_connected(tx),
            Effect::Directory { removed } => {
                for thread in removed {
                    self.model.cache.forget_thread_view(thread);
                }

                self.finish_mutation(tx, false);
            }
            Effect::Action(effect) => self.on_action(effect, tx),
            Effect::Submission(effect) => self.on_submission(effect, tx),
            Effect::Draft(effect) => self.on_draft(effect, tx),
            Effect::Catalog(effect) => self.on_catalog(effect, tx),
            Effect::Watched(change, _) => self.on_session_change(change, tx),
            Effect::Watch(thread) => self.watch_pane(thread, tx),
            Effect::Switch(environment, thread) => {
                self.reset_environment_view();
                self.reset_git();
                if let Some(request) = self.session().switch_environment(environment, thread) {
                    self.update_core(Msg::Issued(request), None);
                }
                self.finish_mutation(tx, false);
            }
            Effect::Unwatch => self.unwatch_pane(tx),
            Effect::DirectoryJob(effect) => self.on_directory_job(effect, tx),
            Effect::WatchThreadFailed(error) => {
                if let Some(tx) = tx.as_deref_mut() {
                    self.show_toast(
                        tx,
                        "Request failed",
                        Some(viz_client::report(&error)),
                        crate::ui::Tone::Danger,
                    );
                }
                self.finish_mutation(tx, false);
            }
            Effect::Git(git) => self.on_git(git, tx),
        }
    }

    pub(crate) fn thread_action(&mut self, action: viz_client::action::Action, tx: &mut Tx) {
        self.update_core(Msg::Action(action), Some(tx));
    }

    pub(crate) fn run_directory(
        &mut self,
        job: Job,
        tx: Option<&mut Tx>,
        on_triage: impl Fn(&mut Self, ThreadId, viz_client::protocol::Lifecycle, &mut Tx)
        + Send
        + 'static,
    ) {
        let pending = job.clone();
        if !self.spawn_rpc(
            move |live| job.run(live.client),
            move |desktop, tx, reply| {
                let project = desktop.model.project_path().map(str::to_owned);
                for effect in desktop
                    .model
                    .core
                    .update(Msg::DirectoryReply(Box::new(reply), project))
                {
                    if let Effect::DirectoryJob(DirectoryEffect::Triaged(params, prior)) = effect {
                        on_triage(desktop, params.thread, prior, tx);
                    } else {
                        desktop.apply_effect(effect, Some(tx));
                    }
                }
            },
        ) {
            let project = self.model.project_path().map(str::to_owned);
            self.update_core(
                Msg::DirectoryReply(Box::new(pending.offline()), project),
                tx,
            );
        }
    }

    fn on_directory_job(&mut self, effect: DirectoryEffect, tx: Option<&mut Tx>) {
        use crate::state::PaletteSearch;
        let completion = &mut self.model.composer.completion;
        let (title, detail) = match effect {
            DirectoryEffect::Run(job) => return self.run_directory(job, tx, |_, _, _, _| {}),
            DirectoryEffect::Triaged(..) => return,
            DirectoryEffect::Hits(_, hits) => {
                self.model.palette.search = PaletteSearch::Complete(Ok(hits));
                return;
            }
            DirectoryEffect::Files(query, files) => {
                completion.files_query = Some(query);
                completion.files = Some(Ok(files));
                return;
            }
            DirectoryEffect::Failed(DirectoryRequest::Search(_), error) => {
                self.model.palette.search =
                    PaletteSearch::Complete(Err(viz_client::report(&error)));
                return;
            }
            DirectoryEffect::Failed(DirectoryRequest::Files(params), error) => {
                completion.files_query = Some(params.query);
                completion.files = Some(Err(viz_client::report(&error)));
                return;
            }
            DirectoryEffect::Failed(_, error) => ("Request failed", viz_client::report(&error)),
            DirectoryEffect::Kept { path, error } => ("Worktree kept", format!("{path}: {error}")),
        };
        if let Some(tx) = tx {
            self.show_toast(tx, title, Some(detail), crate::ui::Tone::Warning);
        }
    }

    pub(crate) fn request_catalog(&mut self, request: Request, tx: Option<&mut Tx>) {
        self.update_core(Msg::Catalog(request), tx);
    }

    fn catalog_reply(&mut self, reply: viz_client::catalog::Reply, tx: Option<&mut Tx>) {
        let project = self.model.project_path().map(str::to_owned);
        self.update_core(Msg::CatalogReply(Box::new(reply), project), tx);
    }

    fn on_action(&mut self, effect: viz_client::action::ActionEffect, mut tx: Option<&mut Tx>) {
        use viz_client::action::ActionEffect;
        match effect {
            ActionEffect::Run(job) => {
                let pending = job.clone();
                if !self.spawn_rpc(
                    move |live| job.run(live.client),
                    |app, tx, msg| app.update_core(msg.into(), Some(tx)),
                ) {
                    self.update_core(pending.offline().into(), tx.as_deref_mut());
                }
            }
            ActionEffect::Rejected(..) => {}
            ActionEffect::Answered(id) => self.model.requests.forget(&[id]),
            ActionEffect::Failed(action, error) => {
                if let Some(tx) = tx.as_deref_mut() {
                    self.show_toast(
                        tx,
                        format!("Couldn’t {action}"),
                        Some(viz_client::report(&error)),
                        crate::ui::Tone::Danger,
                    );
                }
            }
        }
        self.finish_mutation(tx, true);
    }

    fn on_catalog(&mut self, effect: CatalogEffect, tx: Option<&mut Tx>) {
        use crate::state::Checkouts;
        match effect {
            CatalogEffect::Run(job) => {
                let pending = job.clone();
                if !self.spawn_rpc(
                    move |live| job.run(live.client),
                    |desktop, tx, reply| {
                        desktop.catalog_reply(reply, Some(tx));
                    },
                ) {
                    self.catalog_reply(pending.offline(), tx);
                }
            }
            CatalogEffect::Listed => self.fetch_levels(),
            CatalogEffect::Choices(project, Choices::Both, Some(page), worktrees) => {
                self.model.cache.insert_checkout(
                    (self.model.core.owner().clone(), project),
                    Ok(Checkouts {
                        branches: page.branches,
                        worktrees,
                    }),
                );
            }
            CatalogEffect::Choices(_, Choices::Page(_, offset), Some(mut page), _) => {
                if offset.is_some()
                    && let Some(previous) = self.model.git.branches.take()
                {
                    let mut all = previous.branches;
                    all.append(&mut page.branches);
                    page.branches = all;
                }
                self.model.git.branches = Some(page);
                self.model.git.bump_branches_rev();
            }
            CatalogEffect::Choices(..) => {}
            CatalogEffect::Failed(request, error) => {
                let error = viz_client::catalog::report(&error);
                if let Request::Choices(project, kind) = request {
                    match kind {
                        Choices::Both => self.model.cache.insert_checkout(
                            (self.model.core.owner().clone(), project),
                            Err(error.clone()),
                        ),
                        Choices::Page(..) => self.model.git.error = Some(error.clone()),
                        Choices::Branches | Choices::Worktrees => {}
                    }
                }
                if let Some(tx) = tx {
                    self.show_toast(tx, "Request failed", Some(error), crate::ui::Tone::Warning);
                }
            }
        }
    }

    fn on_git(&mut self, effect: GitEffect, mut tx: Option<&mut Tx>) {
        match effect {
            GitEffect::Watch(thread) => {
                let request = self.session().watch_git(thread);
                self.update_core(Msg::GitIssued(request), None);
                self.reset_git();
            }
            GitEffect::Unwatch => {
                self.session().unwatch_git();
                self.reset_git();
            }
            GitEffect::Status(status) => {
                if let Some(tx) = tx {
                    self.on_git_status(status, tx);
                }
                return;
            }
            GitEffect::Failed(error) => {
                if let Some(tx) = tx.as_deref_mut() {
                    self.show_toast(
                        tx,
                        "Git status unavailable",
                        Some(viz_client::report(&error)),
                        crate::ui::Tone::Warning,
                    );
                }
            }
        }
        self.finish_mutation(tx, true);
    }

    fn lost(&mut self, error: Option<viz_client::Error>, mut tx: Option<&mut Tx>) {
        if let Some(error) = error
            && let Some(tx) = tx.as_deref_mut()
        {
            self.show_toast(
                tx,
                "Lost the connection to the server",
                Some(viz_client::report(&error)),
                crate::ui::Tone::Warning,
            );
        }
        self.disconnected();
        self.finish_mutation(tx, false);
    }

    fn on_submission(&mut self, effect: viz_client::draft::SubmissionEffect, tx: Option<&mut Tx>) {
        use viz_client::draft::SubmissionEffect;
        let detail = match effect {
            SubmissionEffect::Run(job) => {
                self.spawn_rpc(
                    move |live| async move { job.run(&live.client).await },
                    |desktop, tx, msg| {
                        desktop.update_core(Msg::Submission(msg), Some(tx));
                        desktop.finish_mutation(Some(tx), false);
                    },
                );
                return;
            }
            SubmissionEffect::Failed(error) => viz_client::report(&error),
            SubmissionEffect::Unknown => viz_transcript::present::DELIVERY_UNCONFIRMED.into(),
        };
        if let Some(tx) = tx {
            self.show_toast(tx, "Submission", Some(detail), crate::ui::Tone::Danger);
        }
    }

    fn watch_pane(&mut self, thread: ThreadId, tx: Option<&mut Tx>) {
        self.model.connection.live.pending_entries = 0;
        self.model.connection.live.queued_entries.clear();
        self.model.timeline.entry_actions.clear();
        let id = self.session().watch_thread(thread);
        self.update_core(Msg::Issued(WatchRequest { id, thread }), None);
        if !self.model.connected() {
            self.show_thread(thread, false, tx);
        }
    }

    fn unwatch_pane(&mut self, tx: Option<&mut Tx>) {
        self.session().unwatch_thread();
        if self.model.core.target() == Target::Home && self.model.selection.selected().is_some() {
            self.model.selection.switch = PaneSwitch::Fade;
            self.clear_pane();
            if let Some(tx) = tx {
                tx.animated();
            }
        }
    }

    fn handle_connected(&mut self, mut tx: Option<&mut Tx>) {
        self.model.connection.reset_session();
        self.fetch_levels();
        if let Some(baseline) = self.model.core.live() {
            self.show_thread(baseline.thread, true, tx.as_deref_mut());
            if let Some(tx) = tx.as_deref_mut() {
                tx.focus("draft", false);
            }
        }

        self.finish_mutation(tx, false);
    }

    fn on_session_change(&mut self, change: Change, mut tx: Option<&mut Tx>) {
        match change {
            Change::Workspace { .. } | Change::Harnesses | Change::Git { .. } => {}
            Change::ThreadSnapshot { thread, state, .. } => {
                self.show_thread(thread, false, tx.as_deref_mut());
                self.model.cache.retain_open_thread(thread);
                let open = self.model.cache.open_thread_mut(thread);

                open.history = None;
                open.loading = false;
                open.media_slots.clear();
                self.model.connection.live.pending_media.clear();
                self.model.connection.live.queued_media.clear();
                if self.model.selection.selected() == Some(thread) {
                    self.end_history_recall();
                    self.continue_message_jump(tx.as_deref_mut());
                }
                self.apply_thread_state(thread, state.state, tx.as_deref_mut());
                self.finish_mutation(tx, false);
            }
            Change::Thread { thread, change, .. } => {
                let hot = self.thread_change(thread, change, tx.as_deref_mut());
                self.finish_mutation(tx, hot);
            }
        }
    }

    fn thread_change(
        &mut self,
        thread: ThreadId,
        change: ThreadChange,
        tx: Option<&mut Tx>,
    ) -> bool {
        match change {
            ThreadChange::Reset => false,
            ThreadChange::State(state) => {
                self.apply_thread_state(thread, *state, tx);
                false
            }
            ThreadChange::Live(delta) => {
                self.apply_thread_live(thread, delta);
                true
            }
            ThreadChange::Notice(notice) => {
                if let Some(tx) = tx {
                    let tone = notice_tone(notice.severity);
                    self.show_toast(tx, notice.title, notice.description, tone);
                }
                false
            }
            ThreadChange::Upsert(entries) => {
                if self.model.selection.selected() == Some(thread)
                    && self.model.timeline.far_from_bottom
                {
                    self.model.timeline.unseen_activity = true;
                }
                let open = self.model.cache.open_thread_mut(thread);
                if let Some(window) = &mut open.history {
                    window.transcript.revise(&entries);
                }
                if self.model.selection.selected() == Some(thread) {
                    self.continue_message_jump(tx);
                }
                true
            }
        }
    }

    fn disconnected(&mut self) {
        self.model.timeline.entry_actions.clear();
        self.model.palette.invalidate();
        self.model.palette.pages.request = None;
        for page in &mut self.model.palette.pages.stack {
            use crate::state::projects::PagePhase;
            if !matches!(page.phase, PagePhase::Idle) {
                page.phase = PagePhase::Idle;
                page.error = Some("Server disconnected".into());
            }
        }
        if let Some(preview) = &mut self.widgets.file_preview
            && matches!(
                preview.body,
                crate::timeline::file_preview::FilePreviewBody::Loading
            )
        {
            preview.body =
                crate::timeline::file_preview::FilePreviewBody::Error("Server disconnected".into());
        }

        self.model.connection.reset_session();
    }

    fn apply_thread_state(
        &mut self,
        thread: ThreadId,
        mut state: ThreadState,

        mut tx: Option<&mut Tx>,
    ) {
        state.live = None;
        let active = self.model.selection.selected() == Some(thread);
        let gone: Vec<_> = self
            .model
            .cache
            .open_thread(thread)
            .and_then(|open| open.state.as_ref())
            .map(|prior| {
                pending_ids(&prior.requests)
                    .filter(|id| !pending_ids(&state.requests).any(|current| current == *id))
                    .collect()
            })
            .unwrap_or_default();
        if active {
            self.rescue_unsent_answers(&gone, tx.as_deref_mut());
        }
        self.model.requests.forget(&gone);
        let open = self.model.cache.open_thread_mut(thread);
        let deck_changed = active
            && open
                .state
                .as_ref()
                .is_some_and(|prior| prior.requests != state.requests);
        open.state = Some(state);
        if deck_changed && let Some(tx) = &mut tx {
            tx.animated();
        }
    }

    fn rescue_unsent_answers(
        &mut self,
        gone: &[viz_client::protocol::HarnessRequestId],
        tx: Option<&mut Tx>,
    ) {
        if !self.draft_is_empty() {
            return;
        }
        let text = gone
            .iter()
            .filter(|id| !self.model.core.questions().sending(**id))
            .filter_map(|id| self.model.requests.unsent_text(*id))
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.is_empty() {
            return;
        }
        self.replace_draft_with_pills(&text, &[]);
        self.sync_open_draft();
        if let Some(tx) = tx {
            self.show_toast(
                tx,
                "Question closed",
                Some("Your unsent answer was moved to the composer.".into()),
                crate::ui::Tone::Neutral,
            );
        }
    }

    fn apply_thread_live(&mut self, thread: ThreadId, delta: LiveDelta) {
        self.model.core.transcript_mut().apply_live_delta(delta);
        if self.model.selection.selected() == Some(thread) && self.model.timeline.far_from_bottom {
            self.model.timeline.unseen_activity = true;
        }
    }

    pub(crate) fn request_quit(&mut self, tx: &mut Tx) {
        self.update_core(Msg::Draft(Box::new(DraftMsg::Quit)), Some(tx));
    }

    fn on_draft(&mut self, effect: DraftEffect, tx: Option<&mut Tx>) {
        match effect {
            DraftEffect::Exit => {
                if let Some(tx) = tx {
                    tx.quit();
                }
            }
            DraftEffect::Failed(error) => {
                if let Some(tx) = tx {
                    self.show_toast(
                        tx,
                        "Couldn’t sync draft",
                        Some(error),
                        crate::ui::Tone::Danger,
                    );
                }
            }
            DraftEffect::Launch(settings) => {
                if let Some(thread) = self.model.selection.new_thread_mut() {
                    thread.launch = *settings;
                }
            }
            DraftEffect::Show(mut data) => {
                let focused = self.widgets.draft.focused;
                self.replace_draft_with_pills(
                    &std::mem::take(&mut data.text),
                    &std::mem::take(&mut data.pills),
                );
                self.model.composer.draft = data;
                self.widgets.draft.focused = focused;
            }
            task @ (DraftEffect::Local(_)
            | DraftEffect::Run(_)
            | DraftEffect::Schedule { .. }
            | DraftEffect::Cancel(..)) => {
                let Some(ui) = self.ui() else {
                    return;
                };
                self.draft_tasks
                    .perform(task, &self.session, &self.model.core, move |msg| {
                        ui.update(move |desktop, tx| {
                            desktop.update_core(Msg::Draft(Box::new(msg)), Some(tx));
                            desktop.finish_mutation(Some(tx), false);
                        });
                    });
            }
        }
    }

    fn notify_thread_finished(&self, thread: &ThreadSummary) {
        if self.model.disclosure.focused && self.model.selection.selected() == Some(thread.id) {
            return;
        }
        let body = match thread.status {
            ThreadStatus::Idle => "Finished",
            ThreadStatus::Failed => "Failed",
            ThreadStatus::Working => return,
        };
        if let Some(rt) = self.session().runtime() {
            crate::platform::spawn_notify(&rt, thread.id, thread_title(thread), body);
        }
    }
}

const fn notice_tone(severity: viz_client::protocol::NoticeSeverity) -> crate::ui::Tone {
    match severity {
        viz_client::protocol::NoticeSeverity::Info => crate::ui::Tone::Neutral,
        viz_client::protocol::NoticeSeverity::Warning => crate::ui::Tone::Warning,
        viz_client::protocol::NoticeSeverity::Error => crate::ui::Tone::Danger,
    }
}

#[cfg(test)]
mod tests {
    //! What a reconnect, including one after a server restart, does to the
    //! selection. The connection task restores the selected thread's watch
    //! and reports `thread: None` when the server no longer has it.

    use viz_client::{
        Change, ConnectedThread, SessionEvent,
        protocol::{ThreadId, ThreadSnapshot, ThreadStatus},
    };

    use crate::{
        app::Desktop,
        scenes::fixtures::{self, THREAD},
        state::SessionId,
    };

    fn snapshot() -> Box<ThreadSnapshot> {
        Box::new(ThreadSnapshot {
            page: fixtures::empty_page(),
            state: fixtures::thread_state(),
        })
    }

    fn connected(session: u64, watched: Option<ThreadId>) -> SessionEvent {
        fixtures::connected(
            SessionId(session),
            Vec::new(),
            fixtures::list(),
            watched.map(|id| (id, snapshot())),
        )
    }

    /// A live session with `THREAD` selected, then lost.
    fn lost_with_selection() -> Desktop {
        let mut desktop = Desktop::detached();
        desktop.handle_session_event(connected(1, Some(THREAD)), None);
        assert_eq!(desktop.model.selection.selected(), Some(THREAD));
        desktop.handle_session_event(SessionEvent::Fatal("lost".into()), None);
        assert!(!desktop.model.connected());
        assert_eq!(desktop.model.selection.selected(), Some(THREAD));
        desktop
    }

    #[test]
    fn reconnect_restores_the_watched_thread() {
        let mut desktop = lost_with_selection();
        desktop.handle_session_event(connected(2, Some(THREAD)), None);
        assert!(desktop.model.connected());
        assert!(desktop.model.core.is_current(SessionId(2)));
        assert_eq!(desktop.model.selection.selected(), Some(THREAD));
        assert_eq!(
            desktop.model.core.live().map(|watch| watch.thread),
            Some(THREAD)
        );
    }

    #[test]
    fn reconnect_clears_a_thread_the_server_lost() {
        let mut desktop = lost_with_selection();
        desktop.handle_session_event(connected(2, None), None);
        assert!(desktop.model.connected());
        assert_eq!(desktop.model.selection.selected(), None);
        assert_eq!(desktop.model.core.pending(), None);
        assert_eq!(desktop.model.core.live(), None);
    }

    #[test]
    fn deleting_an_unselected_thread_dismisses_its_context_menu() {
        use viz_client::protocol::WorkspaceChange;

        use crate::state::{ContextMenu, ContextMenuTarget};

        let mut desktop = Desktop::detached();
        desktop.handle_session_event(connected(1, Some(THREAD)), None);
        let removed = ThreadId::from_u128(9);
        desktop.model.sidebar.menu = Some(ContextMenu::at(
            ContextMenuTarget::SidebarThread(removed),
            100.0,
            100.0,
        ));
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                change: Change::Workspace {
                    seq: 2,
                    changes: vec![WorkspaceChange::ThreadRemoved { thread: removed }],
                },
            },
            None,
        );
        assert_eq!(desktop.model.selection.selected(), Some(THREAD));
        assert!(desktop.model.sidebar.menu.is_none());
    }

    #[test]
    fn harness_stop_is_available_while_the_builtin_is_idle() {
        use viz_client::{commands::CommandId, protocol::SlashCommand};

        let mut desktop = Desktop::detached();
        let mut event = connected(1, Some(THREAD));
        if let SessionEvent::Connected {
            thread: Some(ConnectedThread {
                state: snapshot, ..
            }),
            ..
        } = &mut event
        {
            snapshot.state.commands.push(SlashCommand {
                name: "stop".into(),
                description: "Stop the dev server".into(),
                hint: None,
            });
        }
        desktop.handle_session_event(event, None);
        let stop = |desktop: &Desktop| {
            crate::state::completion::matching_commands(&desktop.model, "stop", true)
                .into_iter()
                .find(|row| row.name == "stop")
                .expect("a stop completion")
                .command
        };
        assert_eq!(stop(&desktop), None);

        desktop
            .model
            .cache
            .open_thread_mut(THREAD)
            .state
            .as_mut()
            .unwrap()
            .status = ThreadStatus::Working;
        assert_eq!(stop(&desktop), Some(CommandId::Stop));
    }

    #[test]
    fn a_deleted_directory_child_does_not_cancel_its_parent_replacement() {
        use viz_client::protocol::WorkspaceChange;

        const PARENT: ThreadId = ThreadId::from_u128(11);
        const CHILD: ThreadId = ThreadId::from_u128(21);

        let mut desktop = Desktop::detached();
        desktop.handle_session_event(connected(1, Some(CHILD)), None);
        assert_eq!(desktop.model.selection.selected(), Some(CHILD));
        assert!(desktop.model.summary(CHILD).is_some());
        assert!(desktop.model.summary(PARENT).is_some());
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                change: Change::Workspace {
                    seq: 2,
                    changes: vec![WorkspaceChange::ThreadRemoved { thread: CHILD }],
                },
            },
            None,
        );
        assert!(
            desktop.model.summary(CHILD).is_none(),
            "child summary removed"
        );
        // Selection changes when the parent baseline arrives; the deleted
        // predecessor no longer feeds the pane in the meantime.
        assert_eq!(desktop.model.selection.selected(), Some(CHILD));
        assert_eq!(
            desktop.model.core.pending().map(|watch| watch.thread),
            Some(PARENT)
        );
        assert_eq!(desktop.model.core.live(), None);

        let request = desktop
            .model
            .core
            .pending()
            .map(|watch| watch.id)
            .expect("the parent watch was requested");
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                change: Change::ThreadSnapshot {
                    request,
                    thread: PARENT,
                    state: snapshot(),
                },
            },
            None,
        );
        assert_eq!(desktop.model.selection.selected(), Some(PARENT));
        assert_eq!(
            desktop.model.core.live().map(|watch| watch.thread),
            Some(PARENT)
        );
    }

    /// A thread the user starts without choosing a project runs where the
    /// desktop started, in the project there or in that folder newly
    /// registered, as in the TUI and CLI. Choosing no project keeps it out of
    /// one.
    #[test]
    fn new_threads_start_where_the_desktop_started_unless_told_otherwise() {
        use rune::Tx;
        use viz_client::protocol::{Project, ProjectId};

        let root = tempfile::tempdir().expect("temporary directory");
        let root = root.path().canonicalize().expect("canonical root");
        let registered = root.join("registered");
        let unregistered = root.join("unregistered");
        std::fs::create_dir_all(registered.join("nested")).expect("project folder");
        // A checkout of its own, so the folder is its Git root whatever lies
        // above the temporary directory.
        std::fs::create_dir_all(unregistered.join(".git")).expect("plain checkout");
        let project = Project {
            id: ProjectId::new(),
            name: "registered".into(),
            path: registered.display().to_string(),
            head: viz_client::protocol::CheckoutHead::Directory,
        };
        let started_in = |dir: std::path::PathBuf| {
            let mut event = connected(1, None);
            if let SessionEvent::Connected { workspace, .. } = &mut event {
                workspace.state.projects = vec![project.clone()];
            }
            let mut desktop = Desktop::detached();
            desktop.model.launch_dir = dir;
            desktop.handle_session_event(event, None);
            desktop.widgets.draft.text = "hello".into();
            desktop.composer_draft_changed(None);
            desktop
        };
        let project_of = |desktop: &Desktop| {
            desktop
                .model
                .selection
                .new_thread()
                .expect("typing starts a draft")
                .launch
                .project
                .clone()
        };

        let mut desktop = started_in(registered.join("nested"));
        assert_eq!(project_of(&desktop), Some(project.path.clone()));
        desktop.start_without_project(&mut Tx::default());
        assert_eq!(project_of(&desktop), None);

        let desktop = started_in(unregistered.clone());
        assert_eq!(
            project_of(&desktop),
            Some(unregistered.display().to_string())
        );
    }
}
