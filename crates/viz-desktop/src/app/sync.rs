//! Direct handling of [`viz_client::SessionEvent`] and workspace/thread state
//! synchronization on [`Desktop`].

use rune::Tx;
use viz_client::{
    SessionEvent,
    core::{Change, RevisionWindow},
    protocol::{
        Draft, Entry, EntryId, Environment, Harness, LiveDelta, RequestBodyView, ThreadChange,
        ThreadId, ThreadState, ThreadStatus, ThreadSummary, WorkspaceChange, WorkspaceSnapshot,
    },
};

use super::Desktop;
use crate::state::{
    Model, PaneSwitch, SessionId, Status, Ticket, Transcript,
    requests::pending_ids,
    shell::{ThreadWatch, WatchPhase},
    thread_title,
};

impl Desktop {
    /// Handles a sequenced event emitted by [`viz_client::SessionHandle`].
    pub fn on_session_event(&mut self, event: SessionEvent, tx: &mut Tx) {
        self.handle_session_event(event, Some(tx));
    }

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
                self.handle_connected(
                    session,
                    hello,
                    same_host,
                    environments,
                    harnesses,
                    workspace,
                    thread,
                    tx,
                );
            }
            SessionEvent::Change {
                session,
                generation,
                change,
            } => self.on_session_change(session, generation, change, tx),
            SessionEvent::WatchThreadFailed {
                session,
                thread,
                previous,
                generation,
                error,
            } => {
                if self.model.connection.live.id != session {
                    return;
                }
                self.apply_select_failed(
                    ThreadWatch { thread, generation },
                    previous,
                    viz_client::report(&error),
                    tx.as_deref_mut(),
                );
                self.finish_mutation(tx, false);
            }
            SessionEvent::WatchGitFailed { error, .. } => {
                if let Some(tx) = tx.as_deref_mut() {
                    self.show_toast(
                        tx,
                        "Git status unavailable",
                        Some(viz_client::report(&error)),
                        crate::ui::Tone::Warning,
                    );
                }
                self.finish_mutation(tx, true);
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "unpacks SessionEvent::Connected fields directly into workspace and watch sync"
    )]
    fn handle_connected(
        &mut self,
        session: SessionId,
        hello: viz_client::protocol::Hello,
        same_host: bool,
        environments: Vec<viz_client::protocol::Environment>,
        harnesses: Vec<viz_client::protocol::Harness>,
        workspace: viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>,
        thread: Option<(ThreadId, Box<viz_client::protocol::ThreadSnapshot>)>,
        mut tx: Option<&mut Tx>,
    ) {
        let watched = thread.as_ref().map(|(id, _)| *id);
        self.apply_connected(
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
            tx.as_deref_mut(),
        );
        if let Some((thread_id, snapshot)) = thread {
            self.on_session_change(
                session,
                Ticket::default(),
                Change::ThreadSnapshot {
                    thread: thread_id,
                    state: snapshot,
                },
                tx.as_deref_mut(),
            );
        }
        self.finish_mutation(tx, false);
    }

    fn on_session_change(
        &mut self,
        session: SessionId,
        generation: Ticket,
        change: Change,
        mut tx: Option<&mut Tx>,
    ) {
        if self.model.connection.live.id != session {
            return;
        }
        let env = self.model.active_env_key().to_owned();
        match change {
            Change::WorkspaceSnapshot(snapshot) => {
                if is_active_env(&self.model, &env) {
                    self.model.connection.environment.get_or_insert(env);
                    self.apply_workspace_sync(snapshot.seq, snapshot.state, tx.as_deref_mut());
                }
                self.finish_mutation(tx, false);
            }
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
            Change::ThreadSnapshot { thread, state } => {
                let watch = ThreadWatch { thread, generation };
                if self.accept_watch(watch, true, tx.as_deref_mut()) {
                    self.apply_thread_view(
                        thread,
                        &state.page.entries,
                        !state.resumed,
                        state.page.before,
                        tx.as_deref_mut(),
                    );
                    self.apply_thread_state(thread, state.state, true, tx.as_deref_mut());
                }
                self.finish_mutation(tx, false);
            }
            Change::Thread { thread, change } => {
                let watch = ThreadWatch { thread, generation };
                if !self.accept_watch(watch, false, tx.as_deref_mut()) {
                    return;
                }
                let hot = match change {
                    ThreadChange::Reset | ThreadChange::Cursor => false,
                    ThreadChange::State(state) => {
                        self.apply_thread_state(thread, *state, false, tx.as_deref_mut());
                        false
                    }
                    ThreadChange::Live(delta) => {
                        self.apply_thread_live(thread, delta);
                        true
                    }
                    ThreadChange::Upsert(entries) => {
                        if self.model.selection.selected() == Some(thread)
                            && self.model.timeline.far_from_bottom
                        {
                            self.model.timeline.unseen_activity = true;
                        }
                        self.apply_thread_view(thread, &entries, false, None, tx.as_deref_mut());
                        true
                    }
                };
                self.finish_mutation(tx, hot);
            }
            Change::ThreadRemoved { thread } => {
                let watch = ThreadWatch { thread, generation };
                if self.model.selection.watch.remove(watch) {
                    self.model.cache_mut().forget_thread_view(thread);
                    if matches!(self.model.selection.watch, WatchPhase::Closed) {
                        self.model.selection.switch = PaneSwitch::Fade;
                        self.clear_selection();
                        if let Some(tx) = tx.as_deref_mut() {
                            tx.animated();
                        }
                    }
                }
                self.finish_mutation(tx, false);
            }
            Change::Git { thread, status } => {
                if let Some(tx) = tx {
                    self.on_git_status(generation, thread, status, tx);
                }
            }
        }
    }

    fn accept_watch(&mut self, watch: ThreadWatch, baseline: bool, tx: Option<&mut Tx>) -> bool {
        let arrived = baseline && self.model.selection.watch.requested() == Some(watch);
        let live = self.model.selection.watch.accept(watch, baseline);
        if arrived {
            self.show_thread(watch.thread, false, tx);
        }
        live && self.model.selection.selected() == Some(watch.thread)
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
            self.model.cache_mut().workspace.edits.clear();
            self.model.composer.model_menu.loading_levels = None;
            self.abort_draft_writes();
            self.model.connection.reset_session(SessionId(0));
            self.model.cache_mut().cancel_pending_history();
            self.model.selection.watch = WatchPhase::Closed;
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
        self.model.cache_mut().cancel_pending_history();
        self.model.selection.watch = WatchPhase::Closed;
        self.model.connection.live.local_host = payload.local_host;
        self.model.connection.status = Status::Connected {
            version: payload.version,
        };
        self.model.set_workspace_environment(payload.environment);
        self.model.cache_mut().local.draft_writes.reconnect();
        self.model.connection.environments = payload.environments;
        let ticket = self.model.ticket();
        crate::model_picker::refresh_harnesses(&mut self.model, ticket, payload.harnesses);
        if self.model.selection.new_thread().is_none() {
            if let Some(thread) = payload.watched {
                self.show_thread(thread, true, tx.as_deref_mut());
                self.model.selection.watch.begin(ThreadWatch {
                    thread,
                    generation: Ticket::default(),
                });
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
        workspace
            .projects
            .sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.path.cmp(&b.path)));
        let drafts = std::mem::take(&mut workspace.drafts);
        self.model
            .cache_mut()
            .workspace
            .apply_snapshot(rev, workspace);
        self.restore_drafts(drafts, rev);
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
                if let Some(session) = self.session() {
                    session.unwatch_thread();
                }
            }
        }
    }

    fn apply_workspace_delta(
        &mut self,
        rev: u64,
        changes: Vec<WorkspaceChange>,
        tx: Option<&mut Tx>,
    ) {
        self.model.cache_mut().local.draft_writes.advance(rev);
        let mut selected_removed = false;
        let mut fallback = None;
        for change in changes {
            match change {
                WorkspaceChange::ThreadUpsert { thread } => {
                    self.maybe_notify_thread_finished(&thread);
                    self.model
                        .cache_mut()
                        .workspace
                        .apply_change(WorkspaceChange::ThreadUpsert { thread });
                }
                WorkspaceChange::ThreadRemoved { thread } => {
                    if self.model.selection.selected() == Some(thread) {
                        selected_removed = true;
                        fallback = ancestor_fallback(&self.model, thread);
                    }
                    self.model
                        .cache_mut()
                        .workspace
                        .apply_change(WorkspaceChange::ThreadRemoved { thread });
                    self.model.cache_mut().forget_thread_view(thread);
                }
                WorkspaceChange::DraftUpsert { draft } => {
                    if self.model.upsert_draft(*draft, rev) {
                        self.apply_remote_open_draft();
                    }
                }
                WorkspaceChange::DraftRemoved { draft } => {
                    if self.model.remove_draft(draft, rev) {
                        self.apply_remote_open_draft();
                    }
                }
                other => self.model.cache_mut().workspace.apply_change(other),
            }
        }
        self.model.cache_mut().workspace.advance_rev(rev);
        self.model.prune_draft_writes(rev);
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
                if let Some(session) = self.session() {
                    session.unwatch_thread();
                }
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
            self.rescue_unsent_answers(&gone, tx.as_deref_mut());
        }
        self.model.requests.forget(&gone);
        let open = self.model.cache_mut().open_thread_mut(thread);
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
    /// form reads its full body over the content plane.
    pub(crate) fn load_request_bodies(&mut self, thread: ThreadId) {
        let Some(id) = self
            .model
            .cache()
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
        let sent = self.spawn_rpc(
            move |live| async move { live.client.get_request_body(thread, id).await },
            move |desktop, tx, result| {
                desktop.model.requests.loading.remove(&id);
                match result {
                    Ok(body) => {
                        if let Some(request) = desktop
                            .model
                            .cache_mut()
                            .open_thread_existing_mut(thread)
                            .and_then(|open| open.state.as_mut())
                            .and_then(|state| {
                                state.requests.iter_mut().find(|request| {
                                    request.id == id
                                        && request.state
                                            == viz_client::protocol::RequestState::Pending
                                })
                            })
                        {
                            request.body = RequestBodyView::Inline(body);
                        }
                    }
                    Err(error) if !matches!(error, viz_client::Error::Closed) => {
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
        self.model.composer.draft_dirty = true;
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
        let open = self.model.cache_mut().open_thread_mut(thread);
        open.transcript.apply_live_delta(delta);
        if self.model.selection.selected() == Some(thread) && self.model.timeline.far_from_bottom {
            self.model.timeline.unseen_activity = true;
        }
    }

    fn apply_thread_view(
        &mut self,
        thread: ThreadId,
        entries: &[Entry],
        reset: bool,
        before: Option<EntryId>,
        tx: Option<&mut Tx>,
    ) {
        if reset {
            let cache = self.model.cache_mut();
            if let Some(open) = cache.open_thread_existing_mut(thread) {
                open.forget_revisions();
            }
            cache.retain_open_thread(thread);
        }
        let open = self.model.cache_mut().open_thread_mut(thread);
        if reset {
            let mut transcript = Transcript::from_entries(entries.iter(), before);
            transcript.committed_full_rev = open.transcript.committed_full_rev.wrapping_add(1);
            transcript.live_rev = open.transcript.live_rev.wrapping_add(1);
            open.transcript = transcript;
            open.history = None;
            open.loading = false;
            open.media_slots.clear();
            let entries = open.transcript.entry_ids().collect::<Vec<_>>();
            open.revisions
                .set_window(RevisionWindow::Transcript, entries);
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
            let installed = entries
                .iter()
                .filter(|entry| open.transcript.has_entry(entry.id))
                .map(|entry| entry.id)
                .collect::<Vec<_>>();
            open.revisions
                .add_window_entries(RevisionWindow::Transcript, installed);
            if let Some(window) = &open.history {
                let installed = entries
                    .iter()
                    .filter(|entry| window.transcript.has_entry(entry.id))
                    .map(|entry| entry.id)
                    .collect::<Vec<_>>();
                open.revisions
                    .add_window_entries(RevisionWindow::History, installed);
            }
            open.observe_entries(entries);
        }
        if self.model.selection.selected() == Some(thread) {
            self.continue_message_jump(tx);
        }
    }

    fn apply_select_failed(
        &mut self,
        request: ThreadWatch,
        previous: Option<ThreadId>,
        error: String,
        mut tx: Option<&mut Tx>,
    ) {
        if !self.model.selection.watch.fail(request) {
            return;
        }
        match previous {
            Some(thread)
                if self
                    .model
                    .selection
                    .watch
                    .live()
                    .is_some_and(|watch| watch.thread == thread) =>
            {
                self.show_thread(thread, false, tx.as_deref_mut());
            }
            Some(thread) if thread != request.thread => {
                self.model.selection.watch = WatchPhase::Closed;
                self.request_watch(thread, tx.as_deref_mut());
            }
            _ => {
                if self.model.selection.selected().is_some() {
                    self.clear_selection();
                }
                if previous.is_some()
                    && let Some(session) = self.session()
                {
                    session.unwatch_thread();
                }
            }
        }
        if let Some(tx) = tx {
            self.show_toast(tx, "Request failed", Some(error), crate::ui::Tone::Danger);
        }
    }

    fn restore_drafts(&mut self, drafts: Vec<Draft>, rev: u64) {
        if self.model.set_drafts(drafts, rev) {
            self.apply_remote_open_draft();
        }
    }

    fn resend_pending_drafts(&mut self) {
        self.abort_draft_writes();
        let pending: Vec<_> = self
            .model
            .cache()
            .local
            .draft_writes
            .pending()
            .map(|(id, write)| (id, write.ticket, write.draft.clone()))
            .collect();
        for (id, ticket, draft) in pending {
            self.spawn_write_draft(id, ticket, draft, std::time::Duration::ZERO);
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
        let body = match thread.status {
            _ if before == thread.status || watched => return,
            _ if thread.parent.is_some() => return,
            Idle if ran => "Finished",
            Failed if ran => "Failed",
            _ => return,
        };
        if let Some(rt) = self.session().and_then(viz_client::SessionHandle::runtime) {
            crate::platform::spawn_notify(&rt, thread.id, thread_title(thread), body);
        }
    }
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
    watched: Option<ThreadId>,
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

#[cfg(test)]
mod tests {
    //! What a reconnect, including one after a server restart, does to the
    //! selection. The connection task restores the selected thread's watch
    //! and reports `thread: None` when the server no longer has it.

    use viz_client::{
        SessionEvent,
        core::Change,
        protocol::{
            AttachmentCapabilities, EntryPage, Hello, PROTOCOL_VERSION, Snapshot, StreamId,
            ThreadId, ThreadSnapshot, ThreadState, ThreadStatus, WorkspaceSnapshot,
        },
    };

    use crate::{
        app::Desktop,
        scenes::data::{THREAD, list},
        state::{SessionId, Ticket},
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
                stream: StreamId(1),
                seq: 1,
                state: WorkspaceSnapshot {
                    draft_summaries: Vec::new(),
                    projects: Vec::new(),
                    drafts: Vec::new(),
                    threads: list(),
                    delegated: Vec::new(),
                },
            },
            thread: watched.map(|id| (id, snapshot())),
        }
    }

    fn snapshot() -> Box<ThreadSnapshot> {
        Box::new(ThreadSnapshot {
            resumed: false,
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
                options: Vec::new(),
                commands: Vec::new(),
                attachments: AttachmentCapabilities::default(),
                live: None,
                usage: None,
                requests: Vec::new(),
                requests_next: None,
                queue: Vec::new(),
                queue_next: None,
                held: false,
                setup_failure: None,
                capacity: None,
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
        assert_eq!(
            desktop
                .model
                .selection
                .watch
                .live()
                .map(|watch| watch.thread),
            Some(THREAD),
        );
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
        use viz_client::{core::Change, protocol::WorkspaceChange};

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
                generation: Ticket::default(),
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
        use viz_client::{
            commands::CommandId,
            protocol::{CommandSource, SlashCommand},
        };

        let mut desktop = Desktop::detached();
        let mut event = connected(1, Some(THREAD));
        if let SessionEvent::Connected {
            thread: Some((_, snapshot)),
            ..
        } = &mut event
        {
            snapshot.state.commands.push(SlashCommand {
                name: "stop".into(),
                description: "Stop the dev server".into(),
                hint: None,
                source: CommandSource::Command,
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
            .cache_mut()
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
                generation: Ticket::default(),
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
        // Selection changes when the parent baseline arrives, but the watch
        // is already being replaced.
        assert_eq!(desktop.model.selection.selected(), Some(CHILD));
        assert_eq!(
            desktop
                .model
                .selection
                .watch
                .requested()
                .map(|watch| watch.thread),
            Some(PARENT),
        );
        assert_eq!(
            desktop
                .model
                .selection
                .watch
                .live()
                .map(|watch| watch.thread),
            Some(CHILD),
        );

        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                generation: Ticket::default(),
                change: Change::ThreadRemoved { thread: CHILD },
            },
            None,
        );
        assert_eq!(
            desktop.model.selection.selected(),
            Some(CHILD),
            "the deleted predecessor must not clear the pending parent watch"
        );
        let requested = desktop
            .model
            .selection
            .watch
            .requested()
            .expect("parent watch is still pending");
        assert_eq!(requested.thread, PARENT);
        assert_eq!(desktop.model.selection.watch.live(), None);

        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                generation: requested.generation,
                change: Change::ThreadSnapshot {
                    thread: PARENT,
                    state: snapshot(),
                },
            },
            None,
        );
        assert_eq!(desktop.model.selection.selected(), Some(PARENT));
        assert_eq!(
            desktop
                .model
                .selection
                .watch
                .live()
                .map(|watch| watch.thread),
            Some(PARENT),
        );
    }
}
