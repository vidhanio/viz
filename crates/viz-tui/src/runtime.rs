//! Fullscreen runtime: connection, draft safety, async effects, coalesced
//! redraws, terminal driving, and image/clipboard output.
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    future::Future,
    io::{self, IsTerminal as _, Write as _},
    ops::Range,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use futures_util::{Stream, StreamExt as _};
use image::DynamicImage;
use ratatui::{
    Terminal,
    backend::{Backend, CrosstermBackend},
};
use tokio::{
    sync::{broadcast, mpsc},
    time::{MissedTickBehavior, interval},
};
use viz_client::{
    ClientConfig, ClientOptions, ClientState, ConnectionStatus, DraftSlot, Drafts, DraftsError,
    Endpoint, MentionItem, Notice, ThreadView, WorkspaceClient,
    protocol::{
        AttachmentInput, EntryData, EntryId, NoticeLevel, Question, QuestionAnswer, Request,
        RequestId, Response, ThreadId, ThreadStatus,
    },
};
use viz_config::{Component, StateRoot};

use crate::{
    images::{self, ImageNeed, ImageOrigin, Images},
    terminal::{self, Guard},
    text,
    theme::Theme,
    ui::{Action, Ui, ViewData},
};
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Config(#[from] viz_config::Error),
    #[error("driving the terminal: {0}")]
    Terminal(#[from] io::Error),
    #[error("saving draft: {0}")]
    Draft(#[from] DraftsError),
}
const MAX_IMAGE_TASKS: usize = 3;
const FRAME: Duration = Duration::from_millis(16);
const TICK: Duration = Duration::from_millis(150);
const NOTICE_TTL: Duration = Duration::from_secs(5);
#[derive(Debug, Clone)]
enum Startup {
    Auto,
    Thread(ThreadId),
    NewPrompt(String),
    Done,
}
#[derive(Debug, Clone, PartialEq, Eq)]
enum QuestionLifecycle {
    Idle,
    Open {
        thread_id: ThreadId,
        request_id: RequestId,
    },
    Submitting {
        thread_id: ThreadId,
        request_id: RequestId,
    },
    Answered {
        thread_id: ThreadId,
        request_id: RequestId,
    },
}
impl QuestionLifecycle {
    fn matches(&self, thread_id: &ThreadId, request_id: &RequestId) -> bool {
        match self {
            Self::Idle => false,
            Self::Open {
                thread_id: current_thread,
                request_id: current_request,
            }
            | Self::Submitting {
                thread_id: current_thread,
                request_id: current_request,
            }
            | Self::Answered {
                thread_id: current_thread,
                request_id: current_request,
            } => current_thread == thread_id && current_request == request_id,
        }
    }

    const fn is_submitting(&self) -> bool {
        matches!(self, Self::Submitting { .. })
    }
}
#[derive(Debug, Clone)]
enum LaunchKind {
    Startup {
        prompt: String,
    },
    Submit {
        submitted: String,
    },
    Command {
        origin: Option<ThreadId>,
        command_text: String,
    },
}
type Handoff = (
    Box<dyn FnMut() -> io::Result<()> + Send>,
    Box<dyn FnMut() -> io::Result<()> + Send>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redraw {
    Full,
    Diff,
}

#[derive(Debug)]
enum SendOutcome {
    Accepted { clear_error: Option<String> },
    Failed(String),
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct MentionKey {
    thread_id: Option<ThreadId>,
    query: String,
    range: Range<usize>,
}
#[derive(Debug)]
enum TaskResult {
    Mentions(MentionKey, Result<Vec<MentionItem>, String>),
    Image(String, Result<DynamicImage, String>),
    Sent(ThreadId, String, bool, SendOutcome),
    Launched(Result<ThreadId, String>),
    Stopped(ThreadId, Option<String>, Result<(), String>),
    Older(ThreadId, Result<bool, String>),
    Answered(ThreadId, RequestId, Result<(), String>),
    Opened(ThreadId, Result<(), String>),
    Closed(ThreadId, Result<(), String>),
}
struct Runtime {
    client: WorkspaceClient,
    ui: Ui,
    tasks: mpsc::UnboundedSender<TaskResult>,
    root_cwd: PathBuf,
    startup: Startup,
    initial_prompt_for: Option<(ThreadId, String)>,
    draft: DraftSlot,
    launching: Option<LaunchKind>,
    opened_thread: Option<ThreadId>,
    open_failed: Option<ThreadId>,
    switch_op: Option<SwitchOp>,
    connected: bool,
    loading_older: Option<ThreadId>,
    image_requested: HashSet<String>,
    send_inflight: bool,
    question: QuestionLifecycle,
    notice_expiry: Option<Instant>,
    suspend: Box<dyn FnMut() -> io::Result<()> + Send>,
    resume: Box<dyn FnMut() -> io::Result<()> + Send>,
    redraw: Redraw,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwitchOp {
    Open,
    Close,
}
/// Runs the fullscreen terminal client until the user quits.
///
/// # Errors
/// Returns an error when configuration or the terminal cannot be loaded or
/// driven, or when the final draft flush fails.
pub async fn run(
    config: Option<PathBuf>,
    endpoint: Endpoint,
    thread: Option<ThreadId>,
    prompt: Option<String>,
) -> Result<(), TuiError> {
    let (mut runtime, tasks) = Runtime::load(
        config.as_deref(),
        endpoint,
        thread,
        prompt,
        (Box::new(terminal::suspend), Box::new(terminal::resume)),
    )?;
    let guard = Guard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let events = crossterm::event::EventStream::new();
    let mut write_raw = |bytes: &[u8]| -> io::Result<()> {
        let mut stdout = io::stdout();
        stdout.write_all(bytes)?;
        stdout.flush()
    };
    let result = runtime.drive(backend, events, &mut write_raw, tasks).await;
    drop(guard);
    result
}
/// Runs the same runtime over an injected terminal backend, event stream, and
/// raw-output sink; the outermost test seam.
///
/// # Errors
/// Returns a configuration, draft, or terminal error.
#[doc(hidden)]
#[expect(
    clippy::too_many_arguments,
    reason = "the outermost terminal seam injects backend, events, raw output, and suspend/resume"
)]
pub async fn run_with<B, S, W, Suspend, Resume>(
    config: Option<PathBuf>,
    endpoint: Endpoint,
    thread: Option<ThreadId>,
    prompt: Option<String>,
    backend: B,
    events: S,
    mut write_raw: W,
    suspend: Suspend,
    resume: Resume,
) -> Result<(), TuiError>
where
    B: Backend<Error = io::Error> + Send + 'static,
    S: Stream<Item = io::Result<Event>> + Send + 'static,
    W: FnMut(&[u8]) -> io::Result<()> + Send + 'static,
    Suspend: FnMut() -> io::Result<()> + Send + 'static,
    Resume: FnMut() -> io::Result<()> + Send + 'static,
{
    let (mut runtime, tasks) = Runtime::load(
        config.as_deref(),
        endpoint,
        thread,
        prompt,
        (Box::new(suspend), Box::new(resume)),
    )?;
    runtime.drive(backend, events, &mut write_raw, tasks).await
}
impl Runtime {
    fn load(
        config: Option<&Path>,
        endpoint: Endpoint,
        thread: Option<ThreadId>,
        prompt: Option<String>,
        handoff: Handoff,
    ) -> Result<(Self, mpsc::UnboundedReceiver<TaskResult>), TuiError> {
        let (suspend, resume) = handoff;
        let client_config = Component::Client.load::<ClientConfig>(config)?;
        let state_root = StateRoot::load(config)?;
        let drafts = Arc::new(Drafts::load(&state_root));
        let appearance = detect_appearance();
        let mut theme_notice = None;
        let theme = Theme::from_config(&client_config.theme, appearance).unwrap_or_else(|error| {
            theme_notice = Some(format!("theme: {error}"));
            Theme::default_for(appearance)
        });
        let ui = Ui::with_images(
            theme.clone(),
            Images::detect(appearance, Some(theme.canvas_rgb())),
        );
        let prompt = prompt
            .map(|prompt| text::sanitize_content(&prompt))
            .filter(|prompt| !prompt.trim().is_empty());
        let (initial_prompt_for, startup) = match (thread, prompt) {
            (Some(id), Some(prompt)) => (Some((id.clone(), prompt)), Startup::Thread(id)),
            (Some(id), None) => (None, Startup::Thread(id)),
            (None, Some(prompt)) => (None, Startup::NewPrompt(prompt)),
            (None, None) => (None, Startup::Auto),
        };
        let (task_tx, task_rx) = mpsc::unbounded_channel();
        let mut runtime = Self {
            client: WorkspaceClient::connect(endpoint, ClientOptions::default()),
            ui,
            tasks: task_tx,
            root_cwd: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            startup,
            initial_prompt_for,
            draft: DraftSlot::new(drafts),
            launching: None,
            opened_thread: None,
            open_failed: None,
            switch_op: None,
            connected: false,
            loading_older: None,
            image_requested: HashSet::new(),
            send_inflight: false,
            question: QuestionLifecycle::Idle,
            notice_expiry: None,
            suspend,
            resume,
            redraw: Redraw::Diff,
        };
        if let Some(notice) = theme_notice {
            runtime.notice(notice);
        }
        Ok((runtime, task_rx))
    }

    async fn drive<B, S, W>(
        &mut self,
        backend: B,
        events: S,
        write_raw: &mut W,
        tasks: mpsc::UnboundedReceiver<TaskResult>,
    ) -> Result<(), TuiError>
    where
        B: Backend<Error = io::Error> + Send + 'static,
        S: Stream<Item = io::Result<Event>> + Send + 'static,
        W: FnMut(&[u8]) -> io::Result<()>,
    {
        let mut terminal = Terminal::new(backend).map_err(TuiError::Terminal)?;
        terminal.clear().map_err(TuiError::Terminal)?;
        let notices = self.client.subscribe_notices();
        let result = self
            .run_loop(&mut terminal, write_raw, events, notices, tasks)
            .await;
        let text = self.ui.composer_text();
        let mut result = result;
        if let Err(error) = self.draft.flush(&text).await
            && result.is_ok()
        {
            result = Err(TuiError::Draft(error));
        }
        result
    }

    fn spawn(&self, future: impl Future<Output = TaskResult> + Send + 'static) {
        let task_tx = self.tasks.clone();
        tokio::spawn(async move {
            let _sent = task_tx.send(future.await);
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the single select loop keeps event sources and redraw coalescing together"
    )]
    async fn run_loop<B, S, W>(
        &mut self,
        terminal: &mut Terminal<B>,
        write_raw: &mut W,
        events: S,
        mut notices: broadcast::Receiver<Notice>,
        mut task_rx: mpsc::UnboundedReceiver<TaskResult>,
    ) -> Result<(), TuiError>
    where
        B: Backend<Error = io::Error>,
        S: Stream<Item = io::Result<Event>>,
        W: FnMut(&[u8]) -> io::Result<()>,
    {
        let mut input = Box::pin(events);
        let mut state_rx = self.client.state();
        let mut logic_tick = interval(TICK);
        logic_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut frame_tick = interval(FRAME);
        frame_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut dirty = true;
        let mut notices_open = true;
        self.sync_state().await;
        loop {
            tokio::select! {
                event = input.next() => match event {
                    Some(Ok(event)) => {
                        let quiet = matches!(&event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved)
                            || matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Release);
                        if self.handle_event(write_raw, event).await? {
                            break;
                        }
                        dirty |= !quiet;
                    }
                    Some(Err(error)) => return Err(TuiError::Terminal(error)),
                    None => break,
                },
                changed = state_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    self.sync_state().await;
                    dirty = true;
                }
                notice = notices.recv(), if notices_open => match notice {
                    Ok(notice) => {
                        self.notice(format!("{}: {}", notice_level_label(notice.level), notice.message));
                        dirty = true;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => notices_open = false,
                },
                result = task_rx.recv() => if let Some(result) = result {
                    self.handle_task_result(result).await;
                    dirty = true;
                },
                _ = logic_tick.tick() => dirty |= self.tick().await,
                _ = frame_tick.tick() => if dirty {
                    self.draw(terminal, write_raw)?;
                    dirty = false;
                },
            }
        }
        Ok(())
    }

    async fn handle_event<W>(&mut self, write_raw: &mut W, event: Event) -> Result<bool, TuiError>
    where
        W: FnMut(&[u8]) -> io::Result<()>,
    {
        if self.question.is_submitting() {
            let quit = matches!(
                &event,
                Event::Key(key)
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && key.code == KeyCode::Char('q')
            );
            if !quit {
                if matches!(event, Event::Resize(_, _)) {
                    self.ui.invalidate_question_visibility();
                }
                return Ok(false);
            }
        }
        let actions = match event {
            Event::Key(key) => self.ui.handle_key(key),
            Event::Mouse(mouse) => self.ui.handle_mouse(mouse),
            Event::Paste(text) => self.ui.handle_paste(&text),
            Event::Resize(_, _) => {
                self.ui.invalidate_question_visibility();
                Vec::new()
            }
            Event::FocusGained | Event::FocusLost => Vec::new(),
        };
        self.handle_actions(write_raw, actions).await
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "commands hidden from the TUI surface are declined honestly"
    )]
    async fn handle_actions<W>(
        &mut self,
        write_raw: &mut W,
        actions: Vec<Action>,
    ) -> Result<bool, TuiError>
    where
        W: FnMut(&[u8]) -> io::Result<()>,
    {
        for action in actions {
            match action {
                Action::Quit => return Ok(true),
                Action::OpenThread(id) => self.open_explicit(id).await,
                Action::Submit => self.submit().await,
                Action::Interrupt => {
                    let selected = self.ui.selected_thread().cloned();
                    if let Some(id) = selected.filter(|id| self.is_thread_busy(id)) {
                        self.spawn_stop(id, None);
                    } else {
                        return Ok(true);
                    }
                }
                Action::RequestMention {
                    thread_id,
                    query,
                    range,
                } => self.request_mention(MentionKey {
                    thread_id,
                    query,
                    range,
                }),
                Action::Answer {
                    thread_id,
                    request_id,
                    answer,
                } => self.start_answer(thread_id, request_id, answer),
                Action::Command { id, args } => match id {
                    viz_client::commands::CommandId::New => self.command_new(args),
                    viz_client::commands::CommandId::Stop => self.command_stop(),
                    other => self.notice(format!(
                        "/{} is not available in the TUI yet",
                        other.spec().slash.unwrap_or("command")
                    )),
                },
                Action::LoadOlder(thread_id) => self.request_older(thread_id),
                Action::OpenLink(uri) => self.open_link(&uri),
                Action::Copy(text) => {
                    self.notice(format!("copied {} chars", text.chars().count()));
                    let payload = STANDARD.encode(text.as_bytes());
                    let sequence = format!("\x1b]52;c;{payload}\x1b\\");
                    write_raw(sequence.as_bytes()).map_err(TuiError::Terminal)?;
                }
                Action::EditInEditor => self.edit_externally().await?,
                Action::Notice(message) => self.notice(message),
            }
        }
        Ok(false)
    }

    fn draw<B, W>(&mut self, terminal: &mut Terminal<B>, write_raw: &mut W) -> Result<(), TuiError>
    where
        B: Backend<Error = io::Error>,
        W: FnMut(&[u8]) -> io::Result<()>,
    {
        if self.redraw == Redraw::Full {
            let area = terminal.size().map_err(TuiError::Terminal)?.into();
            terminal.resize(area).map_err(TuiError::Terminal)?;
            self.redraw = Redraw::Diff;
        }
        let state = self.client.snapshot();
        let groups = state.workspace.repo_groups();
        let selected = self.ui.selected_thread().cloned();
        let view = selected.as_ref().and_then(|id| state.workspace.thread(id));
        let data = ViewData {
            groups: &groups,
            open: view,
            connection: Some(&state.connection),
            loading_older: selected.is_some() && self.loading_older == selected,
            question_submitting: self.question.is_submitting(),
        };
        let ui = &mut self.ui;
        terminal
            .draw(|frame| ui.render(frame, &data))
            .map_err(TuiError::Terminal)?;
        let evicted = self.ui.take_evicted_image_ids();
        if !evicted.is_empty() {
            let sequence: String = evicted
                .into_iter()
                .map(Images::kitty_delete_sequence)
                .collect();
            write_raw(sequence.as_bytes()).map_err(TuiError::Terminal)?;
        }
        let needs = self.ui.visible_image_needs().to_vec();
        self.schedule_images(&state, needs);
        Ok(())
    }

    fn notice(&mut self, message: impl Into<String>) {
        self.ui.show_notice(message);
        self.notice_expiry = Some(Instant::now() + NOTICE_TTL);
    }

    async fn sync_state(&mut self) {
        let state = self.client.snapshot();
        if !matches!(state.connection, ConnectionStatus::Connected { .. }) {
            self.connected = false;
            self.sync_from_state();
            return;
        }
        if !self.connected {
            self.connected = true;
            self.open_failed = None;
        }
        self.sync_from_state();
        if let Startup::NewPrompt(prompt) = self.startup.clone() {
            self.startup = Startup::Done;
            if self.launching.is_none() {
                self.start_new_thread(Some(prompt.clone()), LaunchKind::Startup { prompt });
            }
            return;
        }
        if let Startup::Thread(id) = self.startup.clone() {
            if state.workspace.thread_summary(&id).is_some() {
                let _switched = self.switch_thread(id).await;
            } else {
                self.notice(format!(
                    "thread not found: {}",
                    viz_client::short_thread_id(&id)
                ));
                self.startup = Startup::Done;
            }
            self.drive_open();
            self.sync_from_state();
            return;
        }
        let selected = self.ui.selected_thread().cloned();
        if let Some(id) = &selected
            && state.workspace.thread_summary(id).is_none()
            && !self.detach_thread().await
        {
            self.sync_from_state();
            return;
        }
        let selected = self.ui.selected_thread().cloned();
        if let Some(id) = selected {
            if self.draft.active() == Some(&id) {
                self.drive_open();
            } else {
                let _switched = self.switch_thread(id).await;
            }
        } else if self.launching.is_none() && matches!(self.startup, Startup::Auto) {
            if let Some(id) = first_active_thread(&state.workspace) {
                let _switched = self.switch_thread(id).await;
            } else {
                self.drive_open();
            }
        } else {
            self.drive_open();
        }
        self.sync_from_state();
    }

    fn sync_from_state(&mut self) {
        let state = self.client.snapshot();
        let view = self
            .ui
            .selected_thread()
            .and_then(|id| state.workspace.thread(id));
        let commands = view.map_or(&[][..], |view| view.detail().commands.as_slice());
        self.ui.set_harness_commands(commands);
        let pending = view.and_then(|view| view.detail().pending_question.as_ref());
        let selected = self.ui.selected_thread().cloned();
        self.sync_question(pending, selected);
    }

    fn sync_question(&mut self, pending: Option<&Question>, selected: Option<ThreadId>) {
        let Some(question) = pending else {
            if self.question != QuestionLifecycle::Idle {
                self.question = QuestionLifecycle::Idle;
                self.ui.close_question();
            }
            return;
        };
        let Some(thread_id) = selected else {
            return;
        };
        let request_id = question.id();
        if self.question.matches(&thread_id, request_id)
            && (matches!(self.question, QuestionLifecycle::Answered { .. })
                || self.ui.question_id() == Some(request_id))
        {
            return;
        }
        self.question = QuestionLifecycle::Open {
            thread_id,
            request_id: request_id.clone(),
        };
        self.ui.open_question(question.clone());
    }

    async fn detach_thread(&mut self) -> bool {
        let text = self.ui.composer_text();
        if let Err(error) = self.draft.flush(&text).await {
            self.notice(format!("draft: {error}"));
            return false;
        }
        self.draft.clear();
        self.ui.clear_composer();
        self.ui.clear_thread_selection();
        self.ui.close_question();
        self.question = QuestionLifecycle::Idle;
        self.loading_older = None;
        self.drive_open();
        true
    }

    async fn switch_thread(&mut self, id: ThreadId) -> bool {
        if self.draft.active() == Some(&id) && self.ui.selected_thread() == Some(&id) {
            self.drive_open();
            return true;
        }
        let initial = self
            .initial_prompt_for
            .as_ref()
            .filter(|(target, _)| target == &id)
            .map(|(_, prompt)| prompt.as_str());
        let was_unbound = self.draft.active().is_none();
        let before_text = self.ui.composer_text();
        let pending_submitted = match &self.launching {
            Some(LaunchKind::Submit { submitted }) => Some(submitted.as_str()),
            Some(LaunchKind::Command { command_text, .. }) => Some(command_text.as_str()),
            _ => None,
        };
        let current = if was_unbound && pending_submitted == Some(before_text.as_str()) {
            String::new()
        } else {
            before_text.clone()
        };
        let switched = match self.draft.switch(id.clone(), &current, initial).await {
            Ok(switched) => switched,
            Err(error) => {
                self.notice(format!("draft: {error}"));
                return false;
            }
        };
        if initial.is_some() {
            self.initial_prompt_for = None;
        }
        self.ui.select_thread(id);
        if was_unbound && switched.text == before_text {
        } else if was_unbound && !before_text.is_empty() {
            self.ui.replace_composer_keeping_caret(&switched.text);
        } else {
            self.ui.set_composer_text(&switched.text);
        }
        if switched.prompt_merged {
            self.notice("CLI prompt merged with existing draft");
        } else if switched.unbound_merged {
            self.notice("draft: unsent edit merged with thread draft");
        }
        self.ui.close_question();
        self.question = QuestionLifecycle::Idle;
        self.ui.images_mut().clear_failed();
        self.loading_older = None;
        self.startup = Startup::Done;
        self.drive_open();
        self.sync_from_state();
        true
    }

    async fn open_explicit(&mut self, id: ThreadId) {
        if self.open_failed.as_ref() == Some(&id) {
            self.open_failed = None;
        }
        if self.ui.selected_thread() == Some(&id) && self.draft.active() == Some(&id) {
            self.drive_open();
        } else {
            let _switched = self.switch_thread(id).await;
        }
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "opening a thread closes the previous view inside the same queued task"
    )]
    fn drive_open(&mut self) {
        if self.switch_op.is_some() {
            return;
        }
        let desired =
            self.ui.selected_thread().cloned().filter(|id| {
                self.draft.active() == Some(id) && self.open_failed.as_ref() != Some(id)
            });
        if self.opened_thread == desired {
            return;
        }
        if let Some(target) = desired {
            let previous = self.opened_thread.take().filter(|old| old != &target);
            self.switch_op = Some(SwitchOp::Open);
            let client = self.client.clone();
            self.spawn(async move {
                let result = async {
                    if let Some(old) = previous {
                        let _closed = client.close_thread(old).await;
                    }
                    client.open_thread(target.clone()).await
                }
                .await
                .map_err(|error| error.to_string());
                TaskResult::Opened(target, result)
            });
        } else if let Some(old) = self.opened_thread.take() {
            self.switch_op = Some(SwitchOp::Close);
            let client = self.client.clone();
            self.spawn(async move {
                let result = client
                    .close_thread(old.clone())
                    .await
                    .map_err(|error| error.to_string());
                TaskResult::Closed(old, result)
            });
        }
    }

    async fn submit(&mut self) {
        if self.send_inflight {
            self.notice("send already in progress");
            return;
        }
        let text = self.ui.composer_text();
        if text.trim().is_empty() {
            return;
        }
        let selected = self.ui.selected_thread().cloned();
        let active = self.draft.active().cloned();
        let thread_id = match (selected, active) {
            (Some(thread_id), Some(active)) if thread_id == active => thread_id,
            (None, None) => {
                if self.launching.is_some() {
                    self.notice("new thread launch already in progress");
                } else {
                    self.start_new_thread(
                        Some(text.clone()),
                        LaunchKind::Submit { submitted: text },
                    );
                }
                return;
            }
            _ => {
                self.notice("thread draft is not ready");
                return;
            }
        };
        if let Err(error) = self.draft.persist_capture(&thread_id, &text).await {
            self.notice(format!("draft: {error}"));
            return;
        }
        let queued = self.is_thread_busy(&thread_id);
        self.send_inflight = true;
        let (client, drafts) = (self.client.clone(), self.draft.shared());
        self.spawn(async move {
            let outcome = match client
                .send_draft(&drafts, thread_id.clone(), text.clone(), Vec::new())
                .await
            {
                Ok(sent) => SendOutcome::Accepted {
                    clear_error: sent
                        .clear_error
                        .map(|error| format!("draft clear: {error}")),
                },
                Err(error) => SendOutcome::Failed(error.to_string()),
            };
            TaskResult::Sent(thread_id, text, queued, outcome)
        });
    }

    fn command_new(&mut self, args: String) {
        if self.launching.is_some() {
            self.notice("new thread launch already in progress");
            return;
        }
        let origin = self.ui.selected_thread().cloned();
        let command_text = self.ui.composer_text();
        let prompt = (!args.trim().is_empty()).then_some(args);
        self.start_new_thread(
            prompt,
            LaunchKind::Command {
                origin,
                command_text,
            },
        );
    }

    fn start_new_thread(&mut self, prompt: Option<String>, kind: LaunchKind) {
        let state = self.client.snapshot();
        let selected = self
            .ui
            .selected_thread()
            .and_then(|id| state.workspace.thread_summary(id));
        let cwd = selected.map_or_else(
            || self.root_cwd.to_string_lossy().into_owned(),
            |summary| summary.cwd.clone(),
        );
        let harness = selected
            .and_then(|summary| summary.harness.clone())
            .or_else(|| {
                state
                    .workspace
                    .harnesses()
                    .iter()
                    .find(|harness| harness.default)
                    .or_else(|| state.workspace.harnesses().first())
                    .map(|harness| harness.id.clone())
            });
        self.launching = Some(kind);
        let client = self.client.clone();
        self.spawn(async move {
            let request = Request::ThreadLaunch {
                cwd,
                parent: None,
                thread_id: None,
                turn_id: None,
                title: None,
                worktree_branch: None,
                harness,
                model: None,
                options: BTreeMap::new(),
                permissions: None,
                prompt: prompt.filter(|prompt| !prompt.trim().is_empty()),
                attachments: Vec::<AttachmentInput>::new(),
            };
            let result = match client.request(request).await {
                Ok(Response::Thread(detail)) => Ok(detail.summary.id.clone()),
                Ok(other) => Err(format!("unexpected launch response: {other:?}")),
                Err(error) => Err(error.to_string()),
            };
            TaskResult::Launched(result)
        });
    }

    fn command_stop(&mut self) {
        let Some(thread_id) = self.ui.selected_thread().cloned() else {
            self.notice("no thread selected");
            return;
        };
        if !self.is_thread_busy(&thread_id) {
            self.notice("no running turn");
            return;
        }
        self.spawn_stop(thread_id, Some(self.ui.composer_text()));
    }

    fn spawn_stop(&self, thread_id: ThreadId, command_text: Option<String>) {
        let client = self.client.clone();
        self.spawn(async move {
            let result = client
                .stop(thread_id.clone())
                .await
                .map_err(|error| error.to_string());
            TaskResult::Stopped(thread_id, command_text, result)
        });
    }

    fn is_thread_busy(&self, id: &ThreadId) -> bool {
        let state = self.client.snapshot();
        state.workspace.thread(id).map_or_else(
            || {
                state
                    .workspace
                    .thread_summary(id)
                    .is_some_and(|summary| summary.status == ThreadStatus::Working)
            },
            |view| {
                view.detail().running_turn.is_some()
                    || view.detail().summary.status == ThreadStatus::Working
            },
        )
    }

    fn request_older(&mut self, thread_id: ThreadId) {
        if self.loading_older.is_some() || self.ui.selected_thread() != Some(&thread_id) {
            return;
        }
        if !self
            .client
            .snapshot()
            .workspace
            .thread(&thread_id)
            .is_some_and(ThreadView::has_more_older)
        {
            return;
        }
        self.loading_older = Some(thread_id.clone());
        let client = self.client.clone();
        self.spawn(async move {
            let result = client
                .load_older(thread_id.clone())
                .await
                .map_err(|error| error.to_string());
            TaskResult::Older(thread_id, result)
        });
    }

    fn request_mention(&self, key: MentionKey) {
        let state = self.client.snapshot();
        let root = key
            .thread_id
            .as_ref()
            .and_then(|id| state.workspace.thread(id))
            .map(|view| view.detail().summary.cwd.clone())
            .or_else(|| self.root_cwd.to_str().map(ToOwned::to_owned));
        let client = self.client.clone();
        self.spawn(async move {
            let result = client
                .complete_mention(root.as_deref(), &key.query, 8)
                .await
                .map_err(|error| error.to_string());
            TaskResult::Mentions(key, result)
        });
    }

    fn start_answer(&mut self, thread_id: ThreadId, request_id: RequestId, answer: QuestionAnswer) {
        if !matches!(self.question, QuestionLifecycle::Open { .. })
            || !self.question.matches(&thread_id, &request_id)
        {
            return;
        }
        self.question = QuestionLifecycle::Submitting {
            thread_id: thread_id.clone(),
            request_id: request_id.clone(),
        };
        let client = self.client.clone();
        self.spawn(async move {
            let request = Request::QuestionAnswer {
                thread_id: thread_id.clone(),
                request_id: request_id.clone(),
                answer,
            };
            let result = client
                .request(request)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());
            TaskResult::Answered(thread_id, request_id, result)
        });
    }

    fn open_link(&mut self, uri: &str) {
        if !(uri.starts_with("http://") || uri.starts_with("https://")) {
            self.notice(format!("unsupported link: {uri}"));
            return;
        }
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let result = Command::new(opener)
            .arg(uri)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Err(error) = result {
            self.notice(format!("open link: {error}"));
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "async effect results update one coherent runtime state machine"
    )]
    async fn handle_task_result(&mut self, result: TaskResult) {
        match result {
            TaskResult::Mentions(key, result) => {
                if self.ui.selected_thread() == key.thread_id.as_ref() {
                    match result {
                        Ok(items) => self
                            .ui
                            .set_mention_completions(&key.query, key.range, items),
                        Err(error) => self.notice(format!("completion: {error}")),
                    }
                }
            }
            TaskResult::Image(source, result) => {
                self.image_requested.remove(&source);
                match result {
                    Ok(image) => self.ui.images_mut().insert_raw(source, image),
                    Err(error) => {
                        self.ui.images_mut().mark_failed(source);
                        self.notice(format!("image: {error}"));
                    }
                }
            }
            TaskResult::Sent(thread_id, text, queued, outcome) => {
                self.send_inflight = false;
                match outcome {
                    SendOutcome::Accepted { clear_error } => {
                        if self.draft.active() == Some(&thread_id)
                            && self.ui.selected_thread() == Some(&thread_id)
                            && self.ui.composer_text() == text
                        {
                            self.ui.clear_composer();
                        }
                        self.draft
                            .accepted(&thread_id, &text, clear_error.is_some());
                        if let Some(warning) = clear_error {
                            self.notice(warning);
                        } else if queued {
                            self.notice("queued for next turn");
                        }
                    }
                    SendOutcome::Failed(error) => self.notice(format!("send failed: {error}")),
                }
            }
            TaskResult::Launched(result) => self.launched(result).await,
            TaskResult::Stopped(thread_id, command_text, result) => match result {
                Ok(()) => {
                    if self.ui.selected_thread() == Some(&thread_id)
                        && command_text.as_deref() == Some(self.ui.composer_text().as_str())
                    {
                        self.ui.clear_composer();
                    }
                    self.notice("stopping turn");
                }
                Err(error) => self.notice(format!("stop failed: {error}")),
            },
            TaskResult::Older(thread_id, result) => {
                if self.loading_older.as_ref() == Some(&thread_id) {
                    self.loading_older = None;
                }
                if let Err(error) = result {
                    self.notice(format!("older history: {error}"));
                }
            }
            TaskResult::Answered(thread_id, request_id, result) => {
                if !self.question.is_submitting() || !self.question.matches(&thread_id, &request_id)
                {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.question = QuestionLifecycle::Answered {
                            thread_id,
                            request_id,
                        };
                        self.ui.close_question();
                    }
                    Err(error) => {
                        self.question = QuestionLifecycle::Open {
                            thread_id,
                            request_id,
                        };
                        self.notice(format!("answer: {error}"));
                    }
                }
                self.sync_from_state();
            }
            TaskResult::Opened(target, result) => {
                self.switch_op = None;
                match result {
                    Ok(()) => self.opened_thread = Some(target),
                    Err(error) => {
                        self.opened_thread = None;
                        if self.ui.selected_thread() == Some(&target) {
                            self.open_failed = Some(target);
                        }
                        self.notice(format!("open thread: {error}"));
                    }
                }
                self.drive_open();
            }
            TaskResult::Closed(thread_id, result) => {
                self.switch_op = None;
                if let Err(error) = result {
                    self.notice(format!(
                        "close thread {}: {error}",
                        viz_client::short_thread_id(&thread_id)
                    ));
                }
                self.drive_open();
            }
        }
    }

    async fn launched(&mut self, result: Result<ThreadId, String>) {
        let pending = self.launching.take();
        let thread_id = match result {
            Ok(thread_id) => thread_id,
            Err(error) => {
                self.notice(format!("new thread: {error}"));
                self.restore_failed_launch(pending);
                return;
            }
        };
        let started = || format!("started {}", viz_client::short_thread_id(&thread_id));
        match pending {
            Some(LaunchKind::Command {
                origin,
                command_text,
            }) => {
                if let Some(origin_id) = origin.as_ref()
                    && let Err(error) = self.draft.clear_captured(origin_id, &command_text).await
                {
                    self.notice(format!("draft: {error}"));
                }
                let at_origin = self.ui.selected_thread() == origin.as_ref()
                    && self.draft.active() == origin.as_ref();
                if !at_origin {
                    self.notice(started());
                    return;
                }
                if self.ui.composer_text() == command_text {
                    self.ui.clear_composer();
                }
            }
            Some(LaunchKind::Submit { submitted }) => {
                if self.ui.selected_thread().is_some() {
                    self.notice(started());
                    return;
                }
                if self.ui.composer_text() == submitted {
                    self.ui.clear_composer();
                }
                self.startup = Startup::Done;
            }
            Some(LaunchKind::Startup { .. }) => {
                if self.ui.selected_thread().is_some() {
                    self.notice(started());
                    return;
                }
                self.startup = Startup::Done;
            }
            None => return,
        }
        let _switched = self.switch_thread(thread_id).await;
    }

    fn restore_failed_launch(&mut self, pending: Option<LaunchKind>) {
        let selected = self.ui.selected_thread().cloned();
        let active = self.draft.active().cloned();
        let text = match pending {
            Some(LaunchKind::Startup { prompt }) if selected.is_none() => prompt,
            Some(LaunchKind::Submit { submitted }) if selected.is_none() => submitted,
            Some(LaunchKind::Command {
                origin,
                command_text,
            }) if selected == origin && active == origin => command_text,
            _ => return,
        };
        if !self.ui.composer_text().is_empty() {
            return;
        }
        self.ui.set_composer_text(&text);
    }

    async fn edit_externally(&mut self) -> Result<(), TuiError> {
        let text = self.ui.composer_text();
        if let Err(error) = self.draft.flush(&text).await {
            self.notice(format!("draft: {error}"));
            return Ok(());
        }
        let temp = tempfile::NamedTempFile::new().and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.flush()?;
            Ok(file)
        });
        let file = match temp {
            Ok(file) => file,
            Err(error) => {
                self.notice(format!("editor: {error}"));
                return Ok(());
            }
        };
        (self.suspend)().map_err(TuiError::Terminal)?;
        let edited = run_editor(file.path());
        (self.resume)().map_err(TuiError::Terminal)?;
        self.redraw = Redraw::Full;
        match edited.and_then(|()| fs::read_to_string(file.path())) {
            Ok(contents) => {
                self.ui.set_composer_text(&contents);
                let current = self.ui.composer_text();
                if let Err(error) = self.draft.flush(&current).await {
                    self.notice(format!("draft: {error}"));
                }
            }
            Err(error) => self.notice(format!("editor: {error}")),
        }
        Ok(())
    }

    async fn tick(&mut self) -> bool {
        let mut dirty = if self
            .notice_expiry
            .is_some_and(|expiry| Instant::now() >= expiry)
        {
            self.ui.clear_notice();
            self.notice_expiry = None;
            true
        } else {
            false
        };
        let text = self.ui.composer_text();
        if let Err(error) = self.draft.flush(&text).await {
            self.notice(format!("draft: {error}"));
            dirty = true;
        }
        dirty
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "image scheduling matches attachment and tool-line origins together"
    )]
    fn schedule_images(&mut self, state: &ClientState, needs: Vec<ImageNeed>) {
        let selected = self.ui.selected_thread().cloned();
        for need in needs {
            if self.image_requested.contains(&need.source)
                || self.image_requested.len() >= MAX_IMAGE_TASKS
                || self.ui.images_mut().is_failed(&need.source)
            {
                continue;
            }
            let source = need.source.clone();
            match need.origin {
                ImageOrigin::Attachment { digest } => {
                    let Some(thread_id) = selected.clone() else {
                        self.ui.images_mut().mark_failed(source);
                        continue;
                    };
                    self.image_requested.insert(source.clone());
                    let client = self.client.clone();
                    self.spawn(async move {
                        let result = fetch_attachment(&client, thread_id, digest).await;
                        TaskResult::Image(source, result)
                    });
                }
                ImageOrigin::ToolLine { entry, line } => {
                    let Some(uri) = selected
                        .as_ref()
                        .and_then(|id| state.workspace.thread(id))
                        .and_then(|view| tool_line_uri(view, &entry, line))
                    else {
                        self.ui.images_mut().mark_failed(source);
                        continue;
                    };
                    self.image_requested.insert(source.clone());
                    self.spawn(async move {
                        let result = match tokio::task::spawn_blocking(move || {
                            images::decode_data_uri(&uri)
                        })
                        .await
                        {
                            Ok(Some(image)) => Ok(image),
                            Ok(None) => Err("could not decode image data".to_owned()),
                            Err(error) => Err(error.to_string()),
                        };
                        TaskResult::Image(source, result)
                    });
                }
            }
        }
    }
}
fn tool_line_uri(view: &ThreadView, entry: &EntryId, line: usize) -> Option<String> {
    let record = view
        .entries()
        .iter()
        .find(|candidate| &candidate.id == entry)?;
    let EntryData::Tool(call) = &record.data else {
        return None;
    };
    view.tool_output_preview(entry, call)
        .lines
        .get(line)
        .filter(|text| images::parse_data_uri(text).is_some())
        .cloned()
}
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only attachment responses carry image bytes"
)]
async fn fetch_attachment(
    client: &WorkspaceClient,
    thread_id: ThreadId,
    digest: String,
) -> Result<DynamicImage, String> {
    let response = client
        .request(Request::AttachmentGet { thread_id, digest })
        .await
        .map_err(|error| error.to_string())?;
    match response {
        Response::Attachment(data) => tokio::task::spawn_blocking(move || {
            let bytes = STANDARD
                .decode(data.data_base64)
                .map_err(|error| error.to_string())?;
            image::load_from_memory(&bytes).map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())?,
        other => Err(format!("unexpected attachment response: {other:?}")),
    }
}
fn first_active_thread(workspace: &viz_client::Workspace) -> Option<ThreadId> {
    workspace
        .repo_groups()
        .into_iter()
        .flat_map(|group| group.threads)
        .find(|thread| !thread.archived)
        .map(|thread| thread.id.clone())
}
fn run_editor(path: &Path) -> io::Result<()> {
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|key| env::var(key).ok().filter(|value| !value.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_owned());
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("viz-editor")
        .arg(path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{editor} exited with {status}")))
    }
}

const fn notice_level_label(level: NoticeLevel) -> &'static str {
    match level {
        NoticeLevel::Info => "info",
        NoticeLevel::Warning => "warning",
        NoticeLevel::Error => "error",
    }
}
fn detect_appearance() -> viz_client::theme::Appearance {
    use viz_client::theme::Appearance;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Appearance::Dark;
    }
    if matches!(
        terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default()),
        Ok(terminal_colorsaurus::ThemeMode::Light)
    ) {
        Appearance::Light
    } else {
        Appearance::Dark
    }
}
