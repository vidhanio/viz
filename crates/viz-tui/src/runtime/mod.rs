//! Interactive terminal runtime: terminal ownership, fleet subscription loop,
//! and async job orchestration around the pure TEA [`App`].

mod attachments;
mod attachments_io;
mod commands;
mod jobs;
mod recovery;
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
    DraftTarget, Drafts, EnvId, ThreadKey,
    protocol::{AttachmentInput, ThreadId, TurnId},
};
use viz_client::{FleetClient, NoticeKind};
use viz_config::StateRoot;

pub use self::startup::{run, run_with, run_with_images};
use self::{jobs::Done, startup::EditorHost};
use crate::{
    App, Msg,
    images::{AttachmentKey, Images},
};

const DRAFT_DEBOUNCE: Duration = Duration::from_millis(250);
/// Spinner frame time.
const FRAME: Duration = Duration::from_millis(100);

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

struct PendingSteerCapture {
    turn_id: TurnId,
    text: String,
    attachments: Vec<AttachmentInput>,
}

enum LoopEvent {
    Input(Event),
    Changed,
    Notice(Msg),
    Job(Result<(Id, Done), JoinError>),
    DraftTimer,
    Tick,
}

struct Runtime<B: Backend<Error = io::Error>> {
    fleet: FleetClient,
    drafts: Drafts,
    root: StateRoot,
    app: App,
    editor: EditorHost,
    terminal: Terminal<B>,
    jobs: JoinSet<Done>,
    events: EventSource,
    pending_editor: Option<String>,
    draft_flush_at: Option<tokio::time::Instant>,
    images: Images,
    // An initial prompt retry must address the very same thread on the daemon.
    launch_ids: BTreeMap<EnvId, ThreadId>,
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
        self.draft_flush_at = Some(tokio::time::Instant::now() + DRAFT_DEBOUNCE);
    }

    fn flush_drafts(&mut self) {
        match self.drafts.save(&self.root) {
            Ok(()) => {
                self.draft_flush_at = None;
            }
            Err(error) => {
                self.draft_flush_at = None;
                self.app.notice = error.to_string();
            }
        }
    }

    fn flush_drafts_if_dirty(&mut self) {
        if self.drafts.is_dirty() {
            self.flush_drafts();
        }
    }
}

impl<B: Backend<Error = io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn spawn<F>(&mut self, future: F)
    where
        F: Future<Output = Done> + Send + 'static,
    {
        let _handle = self.jobs.spawn(future);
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
            let target = DraftTarget::Thread(key.clone());
            let existing = self.drafts.text(&target).to_owned();
            if let Some(prompt) = prompt
                && let Some(merged) = startup::merge_prompt(&existing, &prompt)
            {
                let _revision = self.drafts.set_text(&target, merged);
                self.flush_drafts();
                if !existing.is_empty() {
                    self.app.notice = "Added to your saved draft".into();
                }
            }
            let _quit = self.dispatch(Msg::Open(key))?;
            return Ok(());
        }
        let target = DraftTarget::New(env);
        let existing = self.drafts.text(&target).to_owned();
        let Some(prompt) = prompt else {
            let _quit = self.dispatch(Msg::Restore(existing))?;
            self.sync_attachments_to_app();
            return Ok(());
        };
        let fresh = !self.drafts.has_draft(&target);
        let merged = if fresh {
            let _revision = self.drafts.set_text(&target, prompt.clone());
            self.flush_drafts();
            prompt
        } else if let Some(merged) = startup::merge_prompt(&existing, &prompt) {
            let _revision = self.drafts.set_text(&target, merged.clone());
            self.flush_drafts();
            self.app.notice = "Added to your saved draft".into();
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
        let target = self.app.current_target();
        let text = self.drafts.text(&target).to_owned();
        let effects = self.app.reduce(Msg::Restore(text), &self.fleet.state());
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
        let mut next_tick = tokio::time::Instant::now();
        let mut animating = false;
        loop {
            if dirty {
                let state = changes.borrow_and_update().clone();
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
                animating = self.app.animating(&state);
            }
            let draft_deadline = self.draft_flush_at;
            let draft_dirty = self.drafts.is_dirty();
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
                    Ok(notice) => {
                        let msg = if notice.notice.kind == NoticeKind::ThreadMissing
                            && let Some(id) = notice.notice.thread_id
                        {
                            Msg::ThreadMissing {
                                key: ThreadKey::new(notice.env, id),
                                message: notice.notice.message,
                            }
                        } else {
                            Msg::Notice(notice.notice.message)
                        };
                        LoopEvent::Notice(msg)
                    }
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
                () = tokio::time::sleep_until(next_tick), if animating => LoopEvent::Tick,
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
                    Ok((_id, done)) => {
                        self.completed(done)?;
                    }
                    Err(error) => {
                        return Err(anyhow::anyhow!("background task panicked: {error}"));
                    }
                },
                LoopEvent::DraftTimer => {
                    self.flush_drafts();
                    continue;
                }
                LoopEvent::Tick => {
                    self.app.frame = self.app.frame.wrapping_add(1);
                    next_tick = tokio::time::Instant::now() + FRAME;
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

    fn recover_steer(
        &mut self,
        key: &ThreadKey,
        capture: PendingSteerCapture,
        error: Option<&str>,
    ) {
        let target = DraftTarget::Thread(key.clone());
        if self.drafts.has_draft(&target) {
            if self.app.active() == Some(key) {
                self.app.notice = error.map_or_else(
                    || "Steer didn't go through; your newer draft is still here".into(),
                    |error| {
                        format!("Steer didn't go through ({error}); your newer draft is still here")
                    },
                );
            }
            return;
        }
        let _revision = self.drafts.set_text(&target, capture.text);
        for attachment in capture.attachments {
            let _revision = self.drafts.add_attachment(&target, attachment);
        }
        self.flush_drafts();
        if self.app.active() == Some(key) {
            self.restore();
        }
        self.app.notice = error.map_or_else(
            || "Steer didn't go through; it's back in the prompt".into(),
            |error| format!("Steer didn't go through ({error}); it's back in the prompt"),
        );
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
