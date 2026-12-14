mod app;
mod attachments;
mod commands;
mod completion;
mod editor;
mod history;
mod markdown;
mod osc;
mod picker;
mod render;
mod terminal;
mod theme;
mod transcript;
mod view;
mod wrap;

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{Event, EventStream};
use futures_util::StreamExt as _;
use tokio::sync::mpsc;
use viz_client::{
    Endpoint, Error, SessionEvent, SessionHandle,
    core::{Effect, Msg},
    protocol::ThreadId,
};

pub use self::app::Settings;
use self::{
    app::{Action, App, Screen, Update},
    terminal::{Frame, Terminal},
};

const FRAME: Duration = Duration::from_millis(16);
const TICK: Duration = Duration::from_millis(80);

#[derive(Debug)]
pub struct Start {
    /// Configured client database directory.
    pub state_dir: PathBuf,
    pub endpoint: Endpoint,
    pub settings: Settings,
    pub thread: Option<ThreadId>,
    pub resume_latest: bool,
    pub pick: bool,
    pub prompt: Option<String>,
    pub cwd: PathBuf,
    pub theme: viz_config::theme::ThemeConfig,
}

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Connect(#[from] Error),
    #[error("{0}")]
    Fatal(String),
    #[error("driving the terminal")]
    Terminal(#[from] std::io::Error),
}

#[derive(Debug, thiserror::Error)]
enum EditorError {
    #[error("writing the prompt to a temporary file")]
    Temp(#[source] std::io::Error),
    #[error(transparent)]
    Command(#[from] viz_client::editor::InvalidEditor),
    #[error("driving the terminal")]
    Terminal(#[source] std::io::Error),
    #[error("running {program}")]
    Run {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("reading the edited prompt")]
    Read(#[source] std::io::Error),
}

struct Running {
    app: App,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    updates: mpsc::UnboundedReceiver<(viz_client::SessionId, Update)>,
    prompt: Option<String>,
}

async fn setup(start: Start) -> Result<Running, TuiError> {
    let store = viz_client::draft::Store::open(&start.state_dir)
        .await
        .map_err(|error| TuiError::Fatal(error.to_string()))?;
    let (send_event, mut events) = mpsc::unbounded_channel();
    let handle = SessionHandle::start(Ok(start.endpoint), start.thread, move |event| {
        if let Err(error) = send_event.send(event) {
            tracing::warn!(%error, "dropping session event after the TUI stopped");
        }
    });
    let (updates, updates_rx) = mpsc::unbounded_channel();
    let mut app = App::new(start.cwd, start.state_dir, start.settings, handle, updates);
    app.timers = viz_client::draft::DraftTasks::new(store.clone());
    app.editor.load_history(history::load(&app.history_path));
    while app.core.online().is_none() {
        let event = events
            .recv()
            .await
            .ok_or_else(|| Error::Closed("the session ended".into()))?;
        for effect in app.core.update(Msg::Session(Box::new(event))) {
            match effect {
                Effect::Draft(viz_client::draft::DraftEffect::Local(job)) => {
                    app.draft_msg(job.run(&store).await);
                    continue;
                }
                Effect::Connected => app.resolve_project(),
                Effect::Lost { error, .. } if error.is_permanent() => return Err(error.into()),
                Effect::Fatal(detail) => return Err(TuiError::Fatal(detail)),
                Effect::Endpoint
                | Effect::Finished(_)
                | Effect::Lost { .. }
                | Effect::Directory { .. }
                | Effect::Watched(..)
                | Effect::WatchThreadFailed(_)
                | Effect::Watch(_)
                | Effect::Switch(..)
                | Effect::Unwatch
                | Effect::DirectoryJob(_)
                | Effect::Git(_)
                | Effect::Action(_)
                | Effect::Draft(_)
                | Effect::Submission(_)
                | Effect::Catalog(_) => {}
            }
            app.apply_effect(effect);
        }
    }
    if start.resume_latest && app.core.thread().is_none() {
        app.resume_latest();
    }
    if start.pick && app.core.thread().is_none() {
        app::options::open_threads(&mut app);
    }
    Ok(Running {
        app,
        events,
        updates: updates_rx,
        prompt: start.prompt,
    })
}

/// Runs the inline TUI until the user quits.
///
/// # Errors
/// Returns an error when the terminal cannot be driven or the session fails.
pub async fn run(start: Start) -> Result<(), TuiError> {
    theme::install(&start.theme).map_err(TuiError::Fatal)?;
    let Running {
        mut app,
        events,
        updates,
        prompt,
    } = setup(start).await?;
    let mut terminal = Terminal::enter()?;
    if let Some(prompt) = prompt {
        app.submit_text(&prompt);
    }
    let result = Session {
        app: &mut app,
        terminal: &mut terminal,
        events,
        updates,
    }
    .run()
    .await;
    let final_rows = view::final_transcript(&mut app, terminal.width());
    terminal.leave(final_rows, &[])?;
    result
}

struct Session<'a> {
    app: &'a mut App,
    terminal: &'a mut Terminal,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    updates: mpsc::UnboundedReceiver<(viz_client::SessionId, Update)>,
}

impl Session<'_> {
    async fn run(mut self) -> Result<(), TuiError> {
        let mut input = EventStream::new();
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        let mut drawn = Instant::now()
            .checked_sub(FRAME)
            .unwrap_or_else(Instant::now);
        loop {
            if self.app.quit == app::Quit::Requested {
                self.app.quit = app::Quit::Flushing;
                self.app.draft_msg(viz_client::draft::DraftMsg::Quit);
            }
            if self.app.quit == app::Quit::Exit {
                return Ok(());
            }
            if dirty && drawn.elapsed() >= FRAME {
                self.draw()?;
                drawn = Instant::now();
                dirty = false;
            }
            let animating = self.app.animating();
            let mut action = Action::None;
            tokio::select! {
                event = input.next(), if self.app.quit == app::Quit::Running => match event {
                    Some(Ok(event)) => action = self.event(event),
                    Some(Err(error)) => return Err(error.into()),
                    None => self.app.quit = app::Quit::Requested,
                },
                incoming = self.events.recv() => {
                    let event = incoming.ok_or_else(|| Error::Closed("the session ended".into()))?;
                    self.app.session_event(event);
                }
                Some(msg) = self.app.draft_rx.recv() => self.app.draft_msg(msg),
                Some((session, update)) = self.updates.recv() => {
                    self.app.on_update(session, update);
                }
                _ = tick.tick(), if animating => {
                    self.app.frame = self.app.frame.wrapping_add(1);
                }
                () = tokio::time::sleep(FRAME.saturating_sub(drawn.elapsed())), if dirty => {}
            }
            input = self.action(action, input).await?;
            dirty = true;
        }
    }

    async fn action(
        &mut self,
        action: Action,
        input: EventStream,
    ) -> Result<EventStream, TuiError> {
        match action {
            Action::Edit(text) => {
                drop(input);
                let edited = self.edit(&text).await;
                match edited {
                    Ok(Some(text)) => self.app.edited(text),
                    Ok(None) => {}
                    Err(error) => self
                        .app
                        .on_failed("open the editor", &viz_client::report(&error)),
                }
                Ok(EventStream::new())
            }
            Action::PasteClipboard => {
                drop(input);
                let remaining = self.app.remaining_attachment_bytes();
                let content =
                    attachments::read_clipboard(remaining, self.app.core.same_host()).await;
                self.app.on_clipboard(content);
                self.app.track_draft();
                Ok(EventStream::new())
            }
            Action::None => Ok(input),
        }
    }

    fn draw(&mut self) -> std::io::Result<()> {
        let document = view::document(self.app, self.terminal.width());
        let control = self.app.reports();
        let frame = Frame {
            control,
            rows: document.rows,
            cursor: document.cursor,
            reset: std::mem::take(&mut self.app.screen) == Screen::Reset,
        };
        self.terminal.draw(frame)
    }

    fn event(&mut self, event: Event) -> Action {
        match event {
            Event::Key(key) => {
                let action = self.app.key(key);
                self.app.track_draft();
                action
            }
            Event::Paste(text) => {
                self.app.paste(&text);
                self.app.track_draft();
                Action::None
            }
            Event::FocusGained => {
                self.app.focused = true;
                if let Some(thread) = self.app.core.thread() {
                    self.app.update_core(Msg::Focus(thread));
                }
                Action::None
            }
            Event::FocusLost => {
                self.app.focused = false;
                Action::None
            }
            Event::Resize(width, height) => {
                self.terminal.resize(width, height);
                Action::None
            }
            Event::Mouse(_) => Action::None,
        }
    }

    async fn edit(&mut self, text: &str) -> Result<Option<String>, EditorError> {
        let mut file = tempfile::Builder::new()
            .prefix("viz-prompt-")
            .suffix(".md")
            .tempfile()
            .map_err(EditorError::Temp)?;
        std::io::Write::write_all(&mut file, text.as_bytes()).map_err(EditorError::Temp)?;
        let editor = viz_client::editor::Editor::from_env()?;
        self.terminal.suspend().map_err(EditorError::Terminal)?;
        let status = editor.open(file.path()).status().await;
        self.terminal.resume().map_err(EditorError::Terminal)?;
        if !status
            .map_err(|source| EditorError::Run {
                program: editor.program().to_owned(),
                source,
            })?
            .success()
        {
            return Ok(None);
        }
        let mut edited = tokio::fs::read_to_string(file.path())
            .await
            .map_err(EditorError::Read)?;
        if edited.ends_with('\n') {
            edited.pop();
        }
        Ok(Some(edited))
    }
}
