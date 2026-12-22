//! Interactive terminal runtime: terminal ownership, fleet subscription loop,
//! and async job orchestration around the pure TEA [`App`].

mod attachments;
mod attachments_io;
mod commands;
mod jobs;
mod startup;
mod timers;
mod workflows;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    future::Future,
    io,
    pin::Pin,
    time::Duration,
};

use crossterm::event::{Event, EventStream, KeyEventKind, MouseButton, MouseEventKind};
use futures_util::{Stream, StreamExt as _};
use ratatui::{Terminal, backend::Backend};
use tokio::task::{Id, JoinError, JoinSet};
use viz_app::{
    Drafts, EnvId, FleetState, ThreadKey,
    protocol::{AttachmentInput, ThreadId, ThreadStatus, TurnId},
};
use viz_client::{FleetClient, ThreadView};
use viz_config::StateRoot;

pub use self::startup::{run, run_with, run_with_images};
use self::{jobs::Done, startup::EditorHost};
use crate::{
    App, LaunchOrigin, Msg,
    images::{AttachmentKey, Images},
};

const DRAFT_DEBOUNCE: Duration = Duration::from_millis(250);

type BoxedEvents = Pin<Box<dyn Stream<Item = io::Result<Event>> + Send>>;

/// Event source that can be paused and recreated around `$EDITOR`.
struct EventSource {
    stream: Option<BoxedEvents>,
    recreate: bool,
}

impl EventSource {
    fn crossterm() -> Self {
        Self {
            stream: Some(Box::pin(EventStream::new())),
            recreate: true,
        }
    }

    fn injected<S>(events: S) -> Self
    where
        S: Stream<Item = io::Result<Event>> + Send + 'static,
    {
        Self {
            stream: Some(Box::pin(events)),
            recreate: false,
        }
    }

    fn pause(&mut self) {
        if self.recreate {
            self.stream = None;
        }
    }

    fn resume(&mut self) {
        if self.recreate {
            self.stream = Some(Box::pin(EventStream::new()));
        }
    }

    async fn next_event(&mut self) -> Option<io::Result<Event>> {
        let stream = self.stream.as_mut()?;
        stream.next().await
    }
}

/// Runtime-only async completion guards cleared if a task panics/cancels.
enum JobGuard {
    Browse,
    Search(u64),
    Attachment(AttachmentKey, u64),
    Send(ThreadKey),
    Launch {
        env: EnvId,
        origin: LaunchOrigin,
    },
    Open(ThreadKey),
    Close(ThreadKey),
    ThreadUpdate(ThreadKey),
    BotTimers {
        env: EnvId,
        bot: String,
    },
    Answer {
        key: ThreadKey,
        request_id: String,
    },
    Usage(u64),
    Worktrees(u64),
    Branches(u64),
    History {
        key: ThreadKey,
        target: viz_app::protocol::EntryId,
    },
}

struct PendingSteerCapture {
    turn_id: TurnId,
    text: String,
    attachments: Vec<AttachmentInput>,
    baseline_rev: u64,
    seen_steering: bool,
}

enum LoopEvent {
    Input(Event),
    Changed,
    Notice(Msg),
    Job(Result<(Id, Done), JoinError>),
    DraftTimer,
}

struct Runtime<B: Backend<Error = io::Error>> {
    fleet: FleetClient,
    drafts: Drafts,
    root: StateRoot,
    app: App,
    editor: EditorHost,
    terminal: Terminal<B>,
    jobs: JoinSet<Done>,
    job_guards: BTreeMap<Id, JobGuard>,
    events: EventSource,
    pending_editor: Option<String>,
    drafts_dirty: bool,
    draft_flush_at: Option<tokio::time::Instant>,
    images: Images,
    // An initial prompt retry must address the very same thread on the daemon.
    launch_ids: BTreeMap<EnvId, ThreadId>,
    // Tabs whose thread views should remain open.
    desired: BTreeSet<ThreadKey>,
    opening: BTreeSet<ThreadKey>,
    closing: BTreeSet<ThreadKey>,
    opened: BTreeSet<ThreadKey>,
    // Only the initial startup handoff may wait for a connection.
    handoff: bool,
    attachment_queue: VecDeque<(AttachmentKey, u64)>,
    attachment_pending: BTreeMap<AttachmentKey, u64>,
    attachment_failed: BTreeSet<AttachmentKey>,
    attachment_active: usize,
    attachment_next_token: u64,
    attachment_active_thread: Option<ThreadKey>,
    mention_inflight: Option<u64>,
    mention_pending: Option<commands::BrowseRequest>,
    search_inflight: Option<u64>,
    search_pending: Option<workflows::SearchRequest>,
    pending_steers: BTreeMap<ThreadKey, PendingSteerCapture>,
}

impl<B: Backend<Error = io::Error>> Drop for Runtime<B> {
    fn drop(&mut self) {
        self.flush_drafts();
        self.fleet.shutdown();
    }
}

impl<B: Backend<Error = io::Error>> Runtime<B> {
    fn schedule_draft_save(&mut self) {
        self.drafts_dirty = true;
        self.draft_flush_at = Some(tokio::time::Instant::now() + DRAFT_DEBOUNCE);
    }

    fn flush_drafts(&mut self) {
        let result = self.drafts.save(&self.root);
        self.drafts_dirty = false;
        self.draft_flush_at = None;
        if let Err(error) = result {
            self.app.notice = error.to_string();
        }
    }

    fn flush_drafts_if_dirty(&mut self) {
        if self.drafts_dirty {
            self.flush_drafts();
        }
    }

    fn persist_now(&mut self) {
        self.flush_drafts();
    }
}

impl<B: Backend<Error = io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn spawn_job<F>(&mut self, guard: Option<JobGuard>, future: F)
    where
        F: Future<Output = Done> + Send + 'static,
    {
        let handle = self.jobs.spawn(future);
        if let Some(guard) = guard {
            let _previous = self.job_guards.insert(handle.id(), guard);
        }
    }

    pub(super) fn startup(
        &mut self,
        env: EnvId,
        thread: Option<ThreadId>,
        prompt: Option<String>,
    ) -> anyhow::Result<()> {
        let prompt = prompt.filter(|text| !text.trim().is_empty());
        if let Some(id) = thread {
            let key = ThreadKey::new(env, id);
            let existing = self.drafts.text(&key).to_owned();
            if let Some(prompt) = prompt
                && let Some(merged) = startup::merge_prompt(&existing, &prompt)
            {
                let _revision = self.drafts.set_text(&key, merged);
                self.persist_now();
                if !existing.is_empty() {
                    self.app.notice = "CLI prompt merged with existing draft".into();
                }
            }
            self.handoff = true;
            let _quit = self.dispatch(Msg::Open(key))?;
            self.handoff = false;
            return Ok(());
        }
        let existing = self.drafts.new_text(&env).to_owned();
        let Some(prompt) = prompt else {
            let _quit = self.dispatch(Msg::Restore(existing))?;
            self.sync_attachments_to_app();
            return Ok(());
        };
        let fresh = !self.drafts.is_new_dirty(&env);
        let merged = if fresh {
            let _revision = self.drafts.set_new_text(&env, prompt.clone());
            self.persist_now();
            prompt
        } else if let Some(merged) = startup::merge_prompt(&existing, &prompt) {
            let _revision = self.drafts.set_new_text(&env, merged.clone());
            self.persist_now();
            self.app.notice = "CLI prompt merged with existing draft".into();
            merged
        } else {
            existing
        };
        let _quit = self.dispatch(Msg::Restore(merged))?;
        self.sync_attachments_to_app();
        if fresh {
            let _quit = self.dispatch(Msg::StartupLaunch)?;
        }
        Ok(())
    }

    fn restore(&mut self) {
        let text = self.app.active().map_or_else(
            || self.drafts.new_text(&self.app.env),
            |key| self.drafts.text(key),
        );
        let effects = self
            .app
            .reduce(Msg::Restore(text.to_owned()), &self.fleet.state());
        if let Err(error) = self.apply_effects(effects) {
            self.app.notice = error.to_string();
        }
        self.sync_attachments_to_app();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the interactive loop handles input, fleet updates, notices, jobs, drafts, and editors"
    )]
    pub(super) async fn listen(&mut self) -> anyhow::Result<()> {
        let mut changes = self.fleet.subscribe();
        let mut notices = self.fleet.subscribe_notices();
        let mut notices_open = true;
        let mut dirty = true;
        loop {
            if dirty {
                let state = changes.borrow_and_update().clone();
                self.reconcile_pending_steers(&state);
                let effects = self.app.reduce(Msg::Refresh, &state);
                if self.apply_effects(effects)? || self.handle_pending_editor().await? {
                    break;
                }
                let mut geometry = crate::Geometry::default();
                let app = &self.app;
                let drafts = &self.drafts;
                let images = &self.images;
                self.terminal
                    .draw(|frame| geometry = app.view_with(frame, &state, drafts, images))?;
                self.sync_attachments(&geometry);
                let effects = self.app.reduce(Msg::Rendered(geometry), &state);
                if self.apply_effects(effects)? || self.handle_pending_editor().await? {
                    break;
                }
                dirty = false;
            }
            let draft_deadline = self.draft_flush_at;
            let draft_dirty = self.drafts_dirty;
            let mut draft_timer = Box::pin(async move {
                if let Some(deadline) = draft_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            });
            let event = tokio::select! {
                event = self.events.next_event() => match event {
                    Some(event) => LoopEvent::Input(event?),
                    None => break,
                },
                change = changes.changed() => {
                    change?;
                    LoopEvent::Changed
                }
                notice = notices.recv(), if notices_open => match notice {
                    Ok(notice) => LoopEvent::Notice(Msg::Notice(notice.notice.message)),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        LoopEvent::Notice(Msg::Refresh)
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        notices_open = false;
                        LoopEvent::Notice(Msg::Refresh)
                    }
                },
                Some(result) = self.jobs.join_next_with_id() => LoopEvent::Job(result),
                () = &mut draft_timer, if draft_dirty => LoopEvent::DraftTimer,
            };
            match event {
                LoopEvent::Input(event) => {
                    if is_ignored_event(&event) {
                        continue;
                    }
                    if self.dispatch(Msg::Input(event))? {
                        break;
                    }
                }
                LoopEvent::Changed => {
                    dirty = true;
                    continue;
                }
                LoopEvent::Notice(msg) => {
                    if self.dispatch(msg)? {
                        break;
                    }
                }
                LoopEvent::Job(result) => match result {
                    Ok((id, done)) => {
                        let _guard = self.job_guards.remove(&id);
                        self.completed(done)?;
                    }
                    Err(error) => {
                        let guard = self.job_guards.remove(&error.id());
                        self.handle_job_error(guard, &error)?;
                    }
                },
                LoopEvent::DraftTimer => {
                    self.flush_drafts();
                    continue;
                }
            }
            if self.handle_pending_editor().await? {
                break;
            }
            dirty = true;
        }
        self.flush_drafts_if_dirty();
        Ok(())
    }

    async fn handle_pending_editor(&mut self) -> anyhow::Result<bool> {
        let Some(text) = self.pending_editor.take() else {
            return Ok(false);
        };
        self.flush_drafts();
        self.events.pause();
        let edited = match &mut self.editor {
            EditorHost::Terminal(guard) => guard.edit_async(&text).await,
            EditorHost::Hook(editor) => editor(&text),
        };
        let reset = self.reset_terminal_view();
        self.events.resume();
        let edited = edited?;
        reset?;
        let quit = self.dispatch(match edited {
            Ok(text) => Msg::Edited(text),
            Err(error) => Msg::Notice(format!("editor: {error}")),
        })?;
        self.flush_drafts();
        Ok(quit)
    }

    fn reset_terminal_view(&mut self) -> io::Result<()> {
        let area = self.terminal.size()?;
        self.terminal
            .resize(ratatui::layout::Rect::new(0, 0, area.width, area.height))
    }

    fn reconcile_pending_steers(&mut self, state: &FleetState) {
        let keys = self.pending_steers.keys().cloned().collect::<Vec<_>>();
        let mut recovered = Vec::new();
        for key in keys {
            let Some(capture) = self.pending_steers.get(&key) else {
                continue;
            };
            let status = state.status(&key);
            let view = state.thread(&key);
            let materialized = view.is_some_and(|view| {
                view.turns().iter().any(|turn| turn.id == capture.turn_id)
                    || view
                        .detail()
                        .running_turn
                        .as_ref()
                        .is_some_and(|running| running.id == capture.turn_id)
            });
            if materialized {
                let _removed = self.pending_steers.remove(&key);
                continue;
            }
            if status == Some(ThreadStatus::Steering) {
                if let Some(capture) = self.pending_steers.get_mut(&key) {
                    capture.seen_steering = true;
                }
                continue;
            }
            let current_rev = view.map_or(0, ThreadView::thread_rev);
            let seen = capture.seen_steering;
            let baseline_rev = capture.baseline_rev;
            let discarded = match status {
                Some(ThreadStatus::Idle | ThreadStatus::Error) => {
                    seen || view.is_none() || current_rev > baseline_rev
                }
                Some(ThreadStatus::Working) => {
                    seen && view.is_some_and(|view| {
                        view.detail()
                            .running_turn
                            .as_ref()
                            .is_none_or(|running| running.id != capture.turn_id)
                    })
                }
                Some(ThreadStatus::Steering | ThreadStatus::WaitingQuestion) | None => false,
            };
            if discarded && let Some(capture) = self.pending_steers.remove(&key) {
                recovered.push((key, capture));
            }
        }
        for (key, capture) in recovered {
            self.recover_steer(&key, capture);
        }
    }

    fn recover_steer(&mut self, key: &ThreadKey, capture: PendingSteerCapture) {
        if self.drafts.is_dirty(key) {
            if self.app.active() == Some(key) {
                self.app.notice = "steer was not applied — newer draft kept".into();
            }
            return;
        }
        let _revision = self.drafts.set_text(key, capture.text);
        for attachment in capture.attachments {
            let _revision = self.drafts.add_attachment(key, attachment);
        }
        self.persist_now();
        if self.app.active() == Some(key) {
            self.restore();
        }
        self.app.notice = "steer was not applied — prompt restored to draft".into();
    }
}

fn is_ignored_event(event: &Event) -> bool {
    match event {
        Event::Key(key) => key.kind == KeyEventKind::Release,
        Event::Mouse(mouse) => !matches!(
            mouse.kind,
            MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
        ),
        Event::FocusGained | Event::FocusLost | Event::Paste(_) | Event::Resize(..) => false,
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    use super::is_ignored_event;

    #[test]
    fn ignored_events_skip_redraw_without_swallowing_input() {
        let mut release = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert!(is_ignored_event(&Event::Key(release)));
        let press = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        assert!(!is_ignored_event(&Event::Key(press)));
        assert!(!is_ignored_event(&Event::Resize(10, 10)));
    }
}
