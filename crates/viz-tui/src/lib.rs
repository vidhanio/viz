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
use viz_client::{Endpoint, Error, SessionEvent, SessionHandle, placement, protocol::ThreadId};

pub use self::app::Settings;
use self::{
    app::{Action, App, Context, Screen, Update},
    terminal::{Frame, Terminal},
};

const FRAME: Duration = Duration::from_millis(16);
const TICK: Duration = Duration::from_millis(80);

#[derive(Debug)]
pub struct Start {
    pub endpoint: Endpoint,
    pub settings: Settings,
    pub thread: Option<ThreadId>,
    pub resume_latest: bool,
    pub pick: bool,
    pub prompt: Option<String>,
    pub cwd: PathBuf,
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
    #[error("can't parse the editor command {0:?}")]
    Command(String),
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
    updates: mpsc::UnboundedReceiver<(viz_client::core::SessionId, Update)>,
}

async fn setup(start: Start) -> Result<Running, TuiError> {
    let (send_event, mut events) = mpsc::unbounded_channel();
    let handle = SessionHandle::start(start.endpoint, start.thread, move |event| {
        if let Err(error) = send_event.send(event) {
            tracing::warn!(%error, "dropping session event after the TUI stopped");
        }
    });
    let connected = initial_connection(&mut events).await?;
    let mut settings = start.settings;
    let (project, register) = placement::resolve(
        &connected.workspace.state.projects,
        &start.cwd,
        settings.project.as_deref(),
        connected.same_host,
    );
    settings.project = project;
    settings.register = register;
    let thread = start.thread.or_else(|| {
        start
            .resume_latest
            .then(|| {
                placement::latest(
                    &connected.workspace.state.threads,
                    settings.project.as_deref(),
                )
            })
            .flatten()
    });
    let context = Context {
        same_host: connected.same_host,
        environment: connected.environment,
        cwd: start.cwd,
    };
    let (updates, updates_rx) = mpsc::unbounded_channel();
    let mut app = App::new(context, settings, handle, updates);
    app.editor.load_history(history::load());
    app.begin(
        app::Connect {
            session: connected.session,
            environments: connected.environments,
            harnesses: connected.harnesses,
            workspace: connected.workspace,
            watched: connected.watched,
        },
        start.resume_latest,
    );
    app.open(thread, start.pick);
    if let Some(prompt) = start.prompt {
        app.submit_text(&prompt);
    }
    Ok(Running {
        app,
        events,
        updates: updates_rx,
    })
}

/// Runs the inline TUI until the user quits.
///
/// # Errors
/// Returns an error when the terminal cannot be driven or the session fails.
pub async fn run(start: Start) -> Result<(), TuiError> {
    let Running {
        mut app,
        events,
        updates,
    } = setup(start).await?;
    theme::detect();
    let mut terminal = Terminal::enter()?;
    let result = Session {
        app: &mut app,
        terminal: &mut terminal,
        events,
        updates,
    }
    .run()
    .await;
    let final_rows = view::final_transcript(&app, terminal.width());
    terminal.leave(final_rows, &[])?;
    result
}

struct Handshake {
    session: viz_client::core::SessionId,
    environment: String,
    same_host: bool,
    environments: Vec<viz_client::protocol::Environment>,
    harnesses: Vec<viz_client::protocol::Harness>,
    workspace: viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>,
    watched: Option<(ThreadId, Box<viz_client::protocol::ThreadSnapshot>)>,
}

async fn initial_connection(
    events: &mut mpsc::UnboundedReceiver<SessionEvent>,
) -> Result<Handshake, TuiError> {
    while let Some(event) = events.recv().await {
        match event {
            SessionEvent::Connected {
                session,
                hello,
                same_host,
                environments,
                harnesses,
                workspace,
                thread,
            } => {
                return Ok(Handshake {
                    session,
                    environment: hello.environment,
                    same_host,
                    environments,
                    harnesses,
                    workspace,
                    watched: thread,
                });
            }
            SessionEvent::Disconnected { error, .. } => return Err(error.into()),
            SessionEvent::Fatal(detail) => return Err(TuiError::Fatal(detail)),
            SessionEvent::Endpoint(_)
            | SessionEvent::Change { .. }
            | SessionEvent::WatchThreadFailed { .. }
            | SessionEvent::WatchGitFailed { .. } => {}
        }
    }
    Err(Error::Closed("the session ended".into()).into())
}

struct Session<'a> {
    app: &'a mut App,
    terminal: &'a mut Terminal,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    updates: mpsc::UnboundedReceiver<(viz_client::core::SessionId, Update)>,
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
            if self.app.quit == app::Quit::Quit {
                self.save_draft_before_quit().await;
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
                event = input.next() => match event {
                    Some(Ok(event)) => action = self.event(event),
                    Some(Err(error)) => return Err(error.into()),
                    None => return Ok(()),
                },
                incoming = self.events.recv() => {
                    let event = incoming.ok_or_else(|| Error::Closed("the session ended".into()))?;
                    self.app.session_event(event);
                }
                Some((session, update)) = self.updates.recv() => {
                    self.app.on_update(session, update);
                }
                _ = tick.tick(), if animating => {
                    self.app.frame = self.app.frame.wrapping_add(1);
                }
                () = tokio::time::sleep(FRAME.saturating_sub(drawn.elapsed())), if dirty => {}
                () = sleep_until(app::draft::draft_due(self.app)) => app::draft::flush_draft(self.app),
            }
            let (next, quit) = self.action(action, input).await?;
            input = next;
            if quit {
                return Ok(());
            }
            dirty = true;
        }
    }

    async fn action(
        &mut self,
        action: Action,
        input: EventStream,
    ) -> Result<(EventStream, bool), TuiError> {
        match action {
            Action::Quit => {
                self.save_draft_before_quit().await;
                Ok((input, true))
            }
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
                Ok((EventStream::new(), false))
            }
            Action::PasteClipboard => {
                drop(input);
                let remaining = self.app.remaining_attachment_bytes();
                let content = attachments::read_clipboard(remaining, self.app.ctx.same_host).await;
                self.app.on_clipboard(content);
                app::draft::track_draft(self.app);
                Ok((EventStream::new(), false))
            }
            Action::None => Ok((input, false)),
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
                app::draft::track_draft(self.app);
                action
            }
            Event::Paste(text) => {
                self.app.paste(&text);
                app::draft::track_draft(self.app);
                Action::None
            }
            Event::FocusGained => {
                self.app.focused = true;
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

    async fn save_draft_before_quit(&mut self) {
        let Some(live) = self.app.live() else {
            return;
        };
        let Some(write) = app::draft::draft_write(self.app) else {
            return;
        };
        let discarding = write.draft.is_none();
        let save = viz_client::core::write_draft(&live.client, write);
        if let Ok(Err(error)) = tokio::time::timeout(Duration::from_secs(2), save).await {
            if discarding {
                tracing::warn!(%error, "couldn't discard the draft before quitting");
            } else {
                tracing::warn!(%error, "couldn't save the draft before quitting");
            }
        }
    }

    async fn edit(&mut self, text: &str) -> Result<Option<String>, EditorError> {
        let mut file = tempfile::Builder::new()
            .prefix("viz-prompt-")
            .suffix(".md")
            .tempfile()
            .map_err(EditorError::Temp)?;
        std::io::Write::write_all(&mut file, text.as_bytes()).map_err(EditorError::Temp)?;
        let editor = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|value| value.to_string_lossy().into_owned())
            .find(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "vi".to_owned());
        let mut words = shlex::split(&editor)
            .filter(|words| !words.is_empty())
            .ok_or_else(|| EditorError::Command(editor.clone()))?;
        let program = words.remove(0);
        self.terminal.suspend().map_err(EditorError::Terminal)?;
        let status = tokio::process::Command::new(&program)
            .args(words)
            .arg(file.path())
            .status()
            .await;
        self.terminal.resume().map_err(EditorError::Terminal)?;
        if !status
            .map_err(|source| EditorError::Run { program, source })?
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

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}
