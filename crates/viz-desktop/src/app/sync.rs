//! Direct handling of [`viz_client::SessionEvent`] and workspace/thread state
//! synchronization on [`Desktop`].

use rune::Tx;
use viz_client::{
    Change, ConnectedThread, SessionEvent, WatchId,
    protocol::{
        Entry, EntryId, Environment, Harness, LiveDelta, RequestBodyView, ThreadChange, ThreadId,
        ThreadState, ThreadStatus, ThreadSummary, WorkspaceChange, WorkspaceSnapshot,
    },
};

use super::Desktop;
use crate::state::{
    Model, PaneSwitch, SessionId, Status, Transcript, requests::pending_ids, thread_title,
};

impl Desktop {
    /// Handles a sequenced event emitted by [`viz_client::SessionHandle`].
    pub fn on_session_event(&mut self, event: SessionEvent, tx: &mut Tx) {
        self.handle_session_event(event, Some(tx));
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch over SessionEvent keeps every replica mutation in event order"
    )]
    pub(crate) fn handle_session_event(&mut self, event: SessionEvent, mut tx: Option<&mut Tx>) {
        match event {
            SessionEvent::Endpoint(endpoint) => {
                self.model.connection.endpoint = Some(endpoint);
                self.finish_mutation(tx, true);
            }
            SessionEvent::Fatal(detail) => {
                self.apply_status_changed(Status::Error(detail));
                self.finish_mutation(tx, false);
            }
            SessionEvent::Disconnected {
                error,
                was_connected,
            } => {
                if was_connected && let Some(tx) = tx.as_deref_mut() {
                    self.show_toast(
                        tx,
                        "Lost the connection to the server",
                        Some(viz_client::report(&error)),
                        crate::ui::Tone::Warning,
                    );
                }
                self.apply_status_changed(Status::from(&error));
                self.finish_mutation(tx, false);
            }
            SessionEvent::Connected {
                session,
                hello,
                same_host,
                environments,
                harnesses,
                workspace,
                thread,
            } => {
                let watched = thread
                    .as_ref()
                    .map(|baseline| (baseline.request, baseline.thread));
                self.handle_connected(
                    ConnectedPayload {
                        session,
                        version: hello.version,
                        environment: hello.environment,
                        local_host: same_host,
                        rev: workspace.seq,
                        environments,
                        harnesses,
                        workspace: workspace.state,
                        watched,
                    },
                    thread,
                    tx,
                );
            }
            SessionEvent::Change { session, change } => {
                self.on_session_change(session, change, tx);
            }
            SessionEvent::WatchThreadFailed {
                session,
                request,
                thread,
                previous,
                error,
            } => {
                if self.model.connection.live.id != session {
                    return;
                }
                self.apply_select_failed(
                    FailedWatch {
                        request,
                        thread,
                        previous,
                        error: viz_client::report(&error),
                    },
                    tx.as_deref_mut(),
                );
                self.finish_mutation(tx, false);
            }
            SessionEvent::WatchGitFailed {
                session,
                request,
                thread,
                error,
            } => {
                if self.model.connection.live.id != session {
                    return;
                }
                self.apply_git_failed(request, thread, &error, tx.as_deref_mut());
                self.finish_mutation(tx, true);
            }
        }
    }

    fn handle_connected(
        &mut self,
        payload: ConnectedPayload,
        thread: Option<ConnectedThread>,
        mut tx: Option<&mut Tx>,
    ) {
        let session = payload.session;
        self.apply_connected(payload, tx.as_deref_mut());
        if let Some(baseline) = thread {
            self.on_session_change(
                session,
                Change::ThreadSnapshot {
                    request: baseline.request,
                    thread: baseline.thread,
                    state: baseline.state,
                },
                tx.as_deref_mut(),
            );
        }
        self.finish_mutation(tx, false);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch over Change keeps workspace and thread application in revision order"
    )]
    fn on_session_change(&mut self, session: SessionId, change: Change, mut tx: Option<&mut Tx>) {
        if self.model.connection.live.id != session {
            return;
        }
        let env = self.model.active_env_key().to_owned();
        match change {
            Change::Workspace { seq, changes } => {
                if is_active_env(&self.model, &env) {
                    self.model.connection.environment.get_or_insert(env);
                    self.apply_workspace_delta(seq, changes, tx.as_deref_mut());
                }
                self.finish_mutation(tx, false);
            }
            Change::Harnesses => {
                self.load_harnesses();
                self.finish_mutation(tx, true);
            }
            Change::ThreadSnapshot {
                request,
                thread,
                state,
            } => {
                if self.accept_watch(request, thread, true, tx.as_deref_mut()) {
                    self.apply_thread_view(
                        thread,
                        ThreadPage {
                            entries: &state.page.entries,
                            before: state.page.before,
                            reset: true,
                        },
                        tx.as_deref_mut(),
                    );
                    self.apply_thread_state(thread, state.state, true, tx.as_deref_mut());
                }
                self.finish_mutation(tx, false);
            }
            Change::Thread {
                request,
                thread,
                change,
            } => {
                if !self.accept_watch(request, thread, false, tx.as_deref_mut()) {
                    return;
                }
                let hot = match change {
                    ThreadChange::Reset => false,
                    ThreadChange::State(state) => {
                        self.apply_thread_state(thread, *state, false, tx.as_deref_mut());
                        false
                    }
                    ThreadChange::Live(delta) => {
                        self.apply_thread_live(thread, delta);
                        true
                    }
                    ThreadChange::Notice(notice) => {
                        if let Some(tx) = tx.as_deref_mut() {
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
                        self.apply_thread_view(
                            thread,
                            ThreadPage {
                                entries: &entries,
                                before: None,
                                reset: false,
                            },
                            tx.as_deref_mut(),
                        );
                        true
                    }
                };
                self.finish_mutation(tx, hot);
            }
            Change::Git {
                request,
                thread,
                status,
            } => {
                if let Some(tx) = tx {
                    self.on_git_status(request, thread, status, tx);
                }
            }
        }
    }

    fn accept_watch(
        &mut self,
        request: WatchId,
        thread: ThreadId,
        baseline: bool,
        tx: Option<&mut Tx>,
    ) -> bool {
        let arrived = baseline && self.model.selection.watch.requested_id() == Some(request);
        let live = self.model.selection.watch.accept(request, thread, baseline);
        if arrived {
            self.show_thread(thread, false, tx);
        }
        live && self.model.selection.selected() == Some(thread)
    }

    fn apply_status_changed(&mut self, status: Status) {
        if matches!(status, Status::Error(_) | Status::Incompatible(_)) {
            self.recover_submissions_direct();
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
                preview.body = crate::timeline::file_preview::FilePreviewBody::Error(
                    "Server disconnected".into(),
                );
            }
            self.model.cache.workspace.clear_thread_edits();
            self.model.composer.model_menu.loading_levels = None;
            self.abort_draft_writes();
            self.model.connection.reset_session(SessionId(0));
            self.model.cache.cancel_pending_history();
            self.model.selection.watch.close();
        }
        self.model.connection.status = status;
    }

    fn apply_connected(&mut self, payload: ConnectedPayload, mut tx: Option<&mut Tx>) {
        if self
            .model
            .connection
            .environment
            .as_deref()
            .is_some_and(|expected| expected != payload.environment)
        {
            return;
        }
        self.model.connection.reset_session(payload.session);
        self.model.cache.cancel_pending_history();
        self.model.selection.watch.close();
        self.model.connection.live.local_host = payload.local_host;
        self.model.connection.status = Status::Connected {
            version: payload.version,
        };
        self.model.set_workspace_environment(payload.environment);
        self.model.connection.environments = payload.environments;
        let ticket = self.model.tickets.next();
        crate::model_picker::refresh_harnesses(&mut self.model, ticket, payload.harnesses);
        if self.model.selection.new_thread().is_none() {
            if let Some((request, thread)) = payload.watched {
                self.show_thread(thread, true, tx.as_deref_mut());
                self.model.selection.watch.begin(request, thread);
                if let Some(tx) = tx.as_deref_mut() {
                    tx.focus("draft", false);
                }
            } else {
                self.clear_selection();
            }
        }
        self.apply_workspace_sync(payload.rev, payload.workspace, tx);
        self.resend_pending_drafts();
    }

    fn apply_workspace_sync(
        &mut self,
        rev: u64,
        mut workspace: WorkspaceSnapshot,
        tx: Option<&mut Tx>,
    ) {
        for thread in &workspace.threads {
            self.maybe_notify_thread_finished(thread);
        }
        let fallback = self
            .model
            .selection
            .selected()
            .and_then(|id| self.model.summary(id))
            .filter(|thread| {
                !workspace
                    .threads
                    .iter()
                    .any(|current| current.id == thread.id)
            })
            .and_then(|old| {
                let mut ancestor = old.parent.filter(|_| {
                    old.parent_environment
                        .as_ref()
                        .is_none_or(|env| Some(env) == self.model.connection.environment.as_ref())
                });
                while let Some(id) = ancestor {
                    if workspace.threads.iter().any(|current| current.id == id) {
                        return Some(id);
                    }
                    ancestor = self.model.summary(id).and_then(|parent| parent.parent);
                }
                None
            });
        workspace.projects.sort_unstable_by(|left, right| {
            left.name.cmp(&right.name).then(left.path.cmp(&right.path))
        });
        self.model.cache.workspace.apply_snapshot(rev, workspace);
        self.follow_draft_directory();
        if self.model.connected()
            && self.model.selection.new_thread().is_none()
            && self
                .model
                .selection
                .selected()
                .is_some_and(|id| self.model.summary(id).is_none())
        {
            if let Some(id) = fallback {
                self.select_thread(id, tx);
            } else {
                self.clear_selection();
                self.session().unwatch_thread();
            }
        }
    }

    fn apply_workspace_delta(
        &mut self,
        rev: u64,
        changes: Vec<WorkspaceChange>,
        tx: Option<&mut Tx>,
    ) {
        let mut selected_removed = false;
        let mut fallback = None;
        for change in changes {
            match change {
                WorkspaceChange::ThreadUpsert { thread } => {
                    self.maybe_notify_thread_finished(&thread);
                    self.model
                        .cache
                        .workspace
                        .apply_change(WorkspaceChange::ThreadUpsert { thread });
                }
                WorkspaceChange::ThreadRemoved { thread } => {
                    self.model.selection.watch.remove(thread);
                    if self.model.selection.selected() == Some(thread) {
                        selected_removed = true;
                        fallback = ancestor_fallback(&self.model, thread);
                    }
                    self.model
                        .cache
                        .workspace
                        .apply_change(WorkspaceChange::ThreadRemoved { thread });
                    self.model.cache.forget_thread_view(thread);
                }
                change @ (WorkspaceChange::ProjectUpsert { .. }
                | WorkspaceChange::ProjectRemoved { .. }
                | WorkspaceChange::DraftSummaryUpsert { .. }
                | WorkspaceChange::DraftRemoved { .. }
                | WorkspaceChange::ChildUpsert { .. }
                | WorkspaceChange::ChildRemoved { .. }
                | WorkspaceChange::Resync) => {
                    self.model.cache.workspace.apply_change(change);
                }
            }
        }
        self.model.cache.workspace.advance_rev(rev);
        self.follow_draft_directory();
        if selected_removed
            && self.model.connected()
            && self.model.selection.new_thread().is_none()
            && self
                .model
                .selection
                .selected()
                .is_some_and(|id| self.model.summary(id).is_none())
        {
            if let Some(id) = fallback.filter(|id| self.model.summary(*id).is_some()) {
                self.select_thread(id, tx);
            } else {
                self.model.selection.switch = PaneSwitch::Fade;
                self.clear_selection();
                if let Some(tx) = tx {
                    tx.animated();
                }
                self.session().unwatch_thread();
            }
        }
    }

    fn apply_thread_state(
        &mut self,
        thread: ThreadId,
        mut state: ThreadState,
        baseline: bool,
        mut tx: Option<&mut Tx>,
    ) {
        let live = state.live.take();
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
        if baseline {
            open.transcript.sync_acp(live.as_ref());
        }
        open.state = Some(state);
        if deck_changed && let Some(tx) = &mut tx {
            tx.animated();
        }
        self.load_request_bodies(thread);
    }

    /// Fetches projected question bodies only when their form is on screen.
    /// Thread-state hydration stays on the bounded projection; only the open
    /// form reads its full body through `request.body`.
    pub(crate) fn load_request_bodies(&mut self, thread: ThreadId) {
        let Some(id) = self
            .model
            .cache
            .open_thread(thread)
            .and_then(|open| open.state.as_ref())
            .and_then(|state| {
                state.requests.iter().find_map(|request| {
                    (matches!(request.body, RequestBodyView::Deferred { .. })
                        && request.state == viz_client::protocol::RequestState::Pending)
                        .then_some(request.id)
                })
            })
        else {
            return;
        };
        if !self.model.requests.loading.insert(id) {
            return;
        }
        let sent =
            self.spawn_rpc(
                move |live| async move {
                    viz_client::content::request_body(&live.client, thread, id).await
                },
                move |desktop, tx, result| {
                    desktop.model.requests.loading.remove(&id);
                    match result {
                        Ok(body) => {
                            if let Some(request) = desktop.model.pending_request_mut(thread, id) {
                                request.body = RequestBodyView::Inline(body);
                            }
                        }
                        Err(error) if !matches!(error, viz_client::Error::Closed(_)) => {
                            desktop.show_toast(
                                tx,
                                "Couldn’t load question",
                                Some(viz_client::report(&error)),
                                crate::ui::Tone::Warning,
                            );
                        }
                        Err(_) => {}
                    }
                },
            );
        if !sent {
            self.model.requests.loading.remove(&id);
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
        let open = self.model.cache.open_thread_mut(thread);
        open.transcript.apply_live_delta(delta);
        if self.model.selection.selected() == Some(thread) && self.model.timeline.far_from_bottom {
            self.model.timeline.unseen_activity = true;
        }
    }

    fn apply_thread_view(&mut self, thread: ThreadId, page: ThreadPage<'_>, tx: Option<&mut Tx>) {
        let ThreadPage {
            entries,
            before,
            reset,
        } = page;
        if reset {
            let cache = &mut self.model.cache;
            if let Some(open) = cache.open_thread_existing_mut(thread) {
                open.pending_history = None;
            }
            cache.retain_open_thread(thread);
        }
        let open = self.model.cache.open_thread_mut(thread);
        if reset {
            let mut transcript = Transcript::from_entries(entries.iter(), before);
            transcript.committed_full_rev = open.transcript.committed_full_rev.wrapping_add(1);
            transcript.live_rev = open.transcript.live_rev.wrapping_add(1);
            open.transcript = transcript;
            open.history = None;
            open.loading = false;
            open.media_slots.clear();
            self.model.connection.live.pending_media.clear();
            self.model.connection.live.queued_media.clear();
            if self.model.selection.selected() == Some(thread) {
                self.end_history_recall();
            }
        } else {
            open.transcript.append(entries.iter());
            if let Some(window) = &mut open.history {
                window.transcript.revise(entries);
            }
            open.observe_entries(entries);
        }
        if self.model.selection.selected() == Some(thread) {
            self.continue_message_jump(tx);
        }
    }

    fn apply_select_failed(&mut self, failure: FailedWatch, mut tx: Option<&mut Tx>) {
        let FailedWatch {
            request,
            thread,
            previous,
            error,
        } = failure;
        if !self.model.selection.watch.fail(request) {
            return;
        }
        match previous {
            Some(previous) if self.model.selection.watch.live() == Some(previous) => {
                self.show_thread(previous, false, tx.as_deref_mut());
            }
            Some(previous) if previous != thread => {
                self.model.selection.watch.close();
                self.request_watch(previous, tx.as_deref_mut());
            }
            _ => {
                if self.model.selection.selected().is_some() {
                    self.clear_selection();
                }
                if previous.is_some() {
                    self.session().unwatch_thread();
                }
            }
        }
        if let Some(tx) = tx {
            self.show_toast(tx, "Request failed", Some(error), crate::ui::Tone::Danger);
        }
    }

    fn resend_pending_drafts(&mut self) {
        self.abort_draft_writes();
        let pending: Vec<_> = self.model.cache.local.sync.reconnect().collect();
        for action in pending {
            self.draft_action(Some(action));
        }
    }

    fn maybe_notify_thread_finished(&self, thread: &ThreadSummary) {
        use ThreadStatus::{Failed, Idle, Working};

        let Some(before) = self.model.summary(thread.id).map(|old| old.status) else {
            return;
        };
        let ran = before == Working;
        let watched =
            self.model.disclosure.focused && self.model.selection.selected() == Some(thread.id);
        if before == thread.status || watched || thread.parent.is_some() {
            return;
        }
        let body = match thread.status {
            Idle if ran => "Finished",
            Failed if ran => "Failed",
            Idle | Working | Failed => return,
        };
        if let Some(rt) = self.session().runtime() {
            crate::platform::spawn_notify(&rt, thread.id, thread_title(thread), body);
        }
    }
}

/// One transcript page applied to a thread's open view.
#[derive(Clone, Copy)]
struct ThreadPage<'a> {
    entries: &'a [Entry],
    before: Option<EntryId>,
    reset: bool,
}

/// A failed watch request and the selection it should fall back to.
struct FailedWatch {
    request: WatchId,
    thread: ThreadId,
    previous: Option<ThreadId>,
    error: String,
}

struct ConnectedPayload {
    session: SessionId,
    version: String,
    environment: String,
    local_host: bool,
    rev: u64,
    environments: Vec<Environment>,
    harnesses: Vec<Harness>,
    workspace: WorkspaceSnapshot,
    watched: Option<(WatchId, ThreadId)>,
}

fn is_active_env(model: &Model, env: &str) -> bool {
    model
        .connection
        .environment
        .as_deref()
        .is_none_or(|active| active == env)
}

fn ancestor_fallback(model: &Model, removed: ThreadId) -> Option<ThreadId> {
    let old = model.summary(removed)?;
    let mut ancestor = old.parent.filter(|_| {
        old.parent_environment
            .as_ref()
            .is_none_or(|env| Some(env) == model.connection.environment.as_ref())
    });
    // A removed ancestor's summary is gone too, so the walk can only step past
    // threads still in the replica; a missing one ends the chain.
    while let Some(id) = ancestor {
        let summary = model.summary(id)?;
        if id != removed {
            return Some(id);
        }
        ancestor = summary.parent;
    }
    None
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
        Change, ConnectedThread, SessionEvent, WatchId,
        protocol::{
            AttachmentCapabilities, EntryPage, Hello, PROTOCOL_VERSION, Snapshot, ThreadId,
            ThreadSnapshot, ThreadState, ThreadStatus, WatchGeneration, WorkspaceSnapshot,
        },
    };

    use crate::{
        app::Desktop,
        scenes::fixtures::{THREAD, list},
        state::SessionId,
    };

    fn connected(session: u64, watched: Option<ThreadId>) -> SessionEvent {
        SessionEvent::Connected {
            session: SessionId(session),
            hello: Hello {
                protocol: PROTOCOL_VERSION,
                version: "test".into(),
                environment: "local".into(),
                host: "test-host".parse().expect("valid host id"),
            },
            same_host: true,
            environments: Vec::new(),
            harnesses: Vec::new(),
            workspace: Snapshot {
                stream: WatchGeneration(1),
                seq: 1,
                state: WorkspaceSnapshot {
                    draft_summaries: Vec::new(),
                    projects: Vec::new(),
                    threads: list(),
                    delegated: Vec::new(),
                },
            },
            thread: watched.map(|thread| ConnectedThread {
                request: WatchId::default(),
                thread,
                state: snapshot(),
            }),
        }
    }

    fn snapshot() -> Box<ThreadSnapshot> {
        Box::new(ThreadSnapshot {
            page: EntryPage {
                entries: Vec::new(),
                before: None,
                after: None,
            },
            state: ThreadState {
                status: ThreadStatus::Idle,
                harness: "claude".into(),
                project: None,
                worktree: None,
                cwd: String::new(),
                additional_directories: Vec::new(),
                options: Vec::new(),
                commands: Vec::new(),
                attachments: AttachmentCapabilities::default(),
                can_fork: false,
                subagents: Vec::new(),
                background: Vec::new(),
                cancellable: Vec::new(),
                live: None,
                usage: None,
                requests: Vec::new(),
                requests_next: None,
                setup_failure: None,
            },
        })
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
        assert_eq!(desktop.model.connection.live.id, SessionId(2));
        assert_eq!(desktop.model.selection.selected(), Some(THREAD));
        assert_eq!(desktop.model.selection.watch.live(), Some(THREAD));
    }

    #[test]
    fn reconnect_clears_a_thread_the_server_lost() {
        let mut desktop = lost_with_selection();
        desktop.handle_session_event(connected(2, None), None);
        assert!(desktop.model.connected());
        assert_eq!(desktop.model.selection.selected(), None);
        assert_eq!(desktop.model.selection.watch.requested(), None);
        assert_eq!(desktop.model.selection.watch.live(), None);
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
        assert_eq!(desktop.model.selection.watch.requested(), Some(PARENT));
        assert_eq!(desktop.model.selection.watch.live(), None);

        let request = desktop
            .model
            .selection
            .watch
            .requested_id()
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
        assert_eq!(desktop.model.selection.watch.live(), Some(PARENT));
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
