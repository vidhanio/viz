//! viz's terminal client: a coding agent on one thread at a time, rendered
//! inline. The `viz` binary runs it as `viz tui`.
//!
//! [`app`] holds the state and decides what to do, [`view`] lays out the
//! document, and [`terminal`] writes differential frames. This module connects
//! them to the client library: it executes effects as requests, feeds server
//! changes back, and reconnects after the connection drops.

mod app;
mod commands;
mod editor;
mod history;
mod markdown;
mod osc;
mod picker;
pub mod placement;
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

use anyhow::Context as _;
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt as _;
use ratatui::text::Line;
use tokio::sync::mpsc;
use viz_client::{
    Client, ContentClient, Driver, Endpoint, Error, Reconnect,
    core::Change,
    driver::{Incoming, RestoredWatches},
    protocol::{
        ClientInfo, ClientKind, CreateProject, EntryAnchor, EntryData, EntryId, ListEntries,
        ListHarnesses, ListWorktrees, Method, ReadGitDiff, ResumeThread, SearchFiles,
        SearchThreads, StopThread, ThreadId, limits,
    },
};

pub use self::app::Settings;
use self::{
    app::{App, Context, Effect, Job, Outcome},
    terminal::{Frame, Terminal},
};

/// Frames are drawn at most this often while output streams.
const FRAME: Duration = Duration::from_millis(16);
/// Transcript matches requested for `/search`.
const SEARCH_LIMIT: u16 = 50;
/// Spinner cadence.
const TICK: Duration = Duration::from_millis(80);

/// What to open on start.
#[derive(Debug)]
pub struct Start {
    pub endpoint: Endpoint,
    pub settings: Settings,
    pub thread: Option<ThreadId>,
    /// Open the most recent thread in this directory's project.
    pub resume_latest: bool,
    /// Open the thread picker.
    pub pick: bool,
    /// Send this as the first prompt.
    pub prompt: Option<String>,
    pub cwd: PathBuf,
}

fn client_info() -> ClientInfo {
    ClientInfo {
        kind: ClientKind::App,
        name: "tui".to_owned(),
    }
}

/// Connects, then runs the TUI until the user quits.
///
/// # Errors
///
/// Returns an error if the first connection fails or the terminal cannot be
/// driven.
pub async fn run(start: Start) -> anyhow::Result<()> {
    let (mut driver, bulk) =
        Driver::connect_with_content(&start.endpoint, client_info(), None).await?;
    let restored = driver.restore_watches(start.thread).await?;
    let same_host = driver.same_host();
    let mut settings = start.settings;
    let (project, register) = placement::resolve(
        &restored.workspace.state.projects,
        &start.cwd,
        settings.project.as_deref(),
        same_host,
    );
    settings.project = project;
    settings.register = register;
    let thread = start.thread.or_else(|| {
        start
            .resume_latest
            .then(|| {
                placement::latest(
                    &restored.workspace.state.threads,
                    settings.project.as_deref(),
                )
            })
            .flatten()
    });
    let context = Context {
        same_host,
        hostname: rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned(),
        environment: driver.hello().environment.clone(),
        cwd: start.cwd,
    };
    let mut app = App::new(context, settings);
    app.editor.load_history(history::load());
    app.on_change(Change::WorkspaceSnapshot(restored.workspace));
    if start.resume_latest && thread.is_none() {
        app.say(Line::styled(
            "No earlier thread here; starting a new one",
            theme::dim(),
        ));
    }
    app.open(thread, start.pick);
    if let Some((thread, state)) = restored.thread {
        app.on_change(Change::ThreadSnapshot { thread, state });
    }
    if let Some(prompt) = start.prompt {
        app.submit_text(&prompt);
    }

    // Before raw mode and the input stream, which would swallow the reply.
    theme::detect();
    let mut terminal = Terminal::enter()?;
    let result = Session {
        app: &mut app,
        terminal: &mut terminal,
        driver: Some(driver),
        content: Some(bulk),
        reconnect: Reconnect::new(start.endpoint, client_info()),
    }
    .run()
    .await;
    let final_rows = view::final_transcript(&mut app, terminal.width());
    terminal.leave(final_rows, &app.farewell())?;
    result
}

struct Session<'a> {
    app: &'a mut App,
    terminal: &'a mut Terminal,
    driver: Option<Driver>,
    /// The bulk channel for full entries, connected alongside `driver`.
    content: Option<ContentClient>,
    reconnect: Reconnect,
}

impl Session<'_> {
    async fn run(mut self) -> anyhow::Result<()> {
        let (outcomes_tx, mut outcomes) = mpsc::unbounded_channel();
        let mut events = EventStream::new();
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        let mut drawn = Instant::now()
            .checked_sub(FRAME)
            .unwrap_or_else(Instant::now);
        loop {
            for effect in self.app.take_effects() {
                dirty = true;
                if let Effect::Edit(text) = effect {
                    // The stream reads stdin in the background; the editor
                    // needs every keystroke until it exits.
                    drop(events);
                    let edited = self.edit(&text).await;
                    events = EventStream::new();
                    match edited {
                        Ok(Some(text)) => {
                            self.app.edited(text);
                            self.app.track_draft();
                        }
                        Ok(None) => {}
                        Err(error) => self.app.on_outcome(Outcome::Failed {
                            action: "open the editor",
                            error: format!("{error:#}"),
                        }),
                    }
                    continue;
                }
                if self.effect(effect, &outcomes_tx).await {
                    return Ok(());
                }
            }
            if dirty && drawn.elapsed() >= FRAME {
                self.draw()?;
                drawn = Instant::now();
                dirty = false;
            }
            let offline = self.driver.is_none();
            let animating = self.app.animating();
            tokio::select! {
                event = events.next() => match event {
                    Some(Ok(event)) => self.event(event),
                    Some(Err(error)) => return Err(error.into()),
                    None => return Ok(()),
                },
                incoming = recv(self.driver.as_mut()) => self.incoming(incoming).await,
                Some(outcome) = outcomes.recv() => self.app.on_outcome(outcome),
                _ = tick.tick(), if animating => self.app.frame = self.app.frame.wrapping_add(1),
                () = tokio::time::sleep(FRAME.saturating_sub(drawn.elapsed())), if dirty => {}
                () = self.reconnect.wait(), if offline => self.reconnect().await,
                () = sleep_until(self.app.draft_due()) => self.app.flush_draft(),
            }
            dirty = true;
        }
    }

    fn draw(&mut self) -> std::io::Result<()> {
        let (rows, cursor) = view::document(self.app, self.terminal.width());
        let control = self.app.reports();
        let reassert_control = self.app.reassert_reports();
        let frame = Frame {
            control,
            reassert_control,
            rows,
            cursor,
            reset: std::mem::take(&mut self.app.reset_screen),
        };
        self.terminal.draw(frame)
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Key(key) => {
                self.app.key(key);
                self.app.track_draft();
            }
            Event::Paste(text) => {
                self.app.paste(&text);
                self.app.track_draft();
            }
            Event::FocusGained => self.app.focused = true,
            Event::FocusLost => self.app.focused = false,
            Event::Resize(width, height) => self.terminal.resize(width, height),
            Event::Mouse(_) => {}
        }
    }

    /// Executes one effect; returns whether to quit.
    async fn effect(&mut self, effect: Effect, outcomes: &mpsc::UnboundedSender<Outcome>) -> bool {
        match effect {
            Effect::Quit => {
                self.save_draft_before_quit().await;
                return true;
            }
            Effect::Watch(thread) => self.watch(thread).await,
            Effect::Unwatch => {
                if let Some(driver) = &mut self.driver {
                    let released = match driver.unwatch_thread().await {
                        Ok(()) => driver.unwatch_git().await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = released {
                        self.failed("release the thread", &error);
                    }
                }
            }
            Effect::Remember(text) => history::append(&text),
            // Handled by the run loop, which owns the input stream.
            Effect::Edit(_) => {}
            Effect::Job(job) => match &self.driver {
                Some(driver) => {
                    let client = driver.requests();
                    let content = self.content.clone();
                    let outcomes = outcomes.clone();
                    tokio::spawn(async move {
                        let _ = outcomes.send(execute(client, content, job).await);
                    });
                }
                None => self
                    .app
                    .on_outcome(failure(&job, "not connected".to_owned())),
            },
        }
        false
    }

    /// Saves the editor's text as the thread's draft, giving up after a moment
    /// so quitting never hangs on a slow connection.
    async fn save_draft_before_quit(&mut self) {
        let (Some(job), Some(driver)) = (self.app.draft_job(), &self.driver) else {
            return;
        };
        let save = execute(driver.requests(), self.content.clone(), job);
        if let Ok(Outcome::Failed { error, .. }) =
            tokio::time::timeout(Duration::from_secs(2), save).await
        {
            tracing::warn!(%error, "couldn't save the draft before quitting");
        }
    }

    /// Watches a thread and its checkout. A checkout watch that fails, such
    /// as outside Git, leaves the footer without a change summary.
    async fn watch(&mut self, thread: ThreadId) {
        let Some(driver) = &mut self.driver else {
            return;
        };
        match driver.watch_thread(thread).await {
            Ok(Some(change)) => self.app.on_change(change),
            Ok(None) => {}
            Err(error) => return self.failed("open the thread", &error),
        }
        let Some(driver) = &mut self.driver else {
            return;
        };
        match driver.watch_git(thread).await {
            Ok(Some(change)) => self.app.on_change(change),
            Ok(None) => {}
            Err(Error::Closed) => self.lost(&Error::Closed),
            Err(error) => tracing::debug!(%error, "couldn't watch the checkout"),
        }
    }

    /// Edits `text` in `$VISUAL` or `$EDITOR` (default `vi`), returning the
    /// result, or `None` if the editor failed. The connection keeps running
    /// while the editor is open.
    async fn edit(&mut self, text: &str) -> anyhow::Result<Option<String>> {
        let mut file = tempfile::Builder::new()
            .prefix("viz-prompt-")
            .suffix(".md")
            .tempfile()?;
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        let editor = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|value| value.to_string_lossy().into_owned())
            .find(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "vi".to_owned());
        let mut words = shlex::split(&editor)
            .filter(|words| !words.is_empty())
            .with_context(|| format!("can't parse the editor command {editor:?}"))?;
        let program = words.remove(0);
        self.terminal.suspend()?;
        let status = tokio::process::Command::new(&program)
            .args(words)
            .arg(file.path())
            .status()
            .await;
        self.terminal.resume()?;
        if !status
            .with_context(|| format!("running {program}"))?
            .success()
        {
            return Ok(None);
        }
        let mut edited = tokio::fs::read_to_string(file.path()).await?;
        if edited.ends_with('\n') {
            edited.pop();
        }
        Ok(Some(edited))
    }

    fn failed(&mut self, action: &'static str, error: &Error) {
        if matches!(error, Error::Closed) {
            self.lost(error);
        } else {
            self.app.on_outcome(Outcome::Failed {
                action,
                error: error.to_string(),
            });
        }
    }

    async fn incoming(&mut self, incoming: Option<Incoming>) {
        let Some(driver) = &mut self.driver else {
            return;
        };
        let Some(incoming) = incoming else {
            self.lost(&Error::Closed);
            return;
        };
        match driver.accept(incoming).await {
            Ok(Some(change)) => self.app.on_change(change),
            Ok(None) => {}
            Err(error) => self.lost(&error),
        }
    }

    fn lost(&mut self, error: &Error) {
        tracing::debug!(%error, "connection lost");
        self.driver = None;
        self.content = None;
        self.reconnect.lost(error);
        self.app.set_offline(Some(error.to_string()));
    }

    async fn reconnect(&mut self) {
        let (mut driver, content) = match self.reconnect.connect().await {
            Ok(connection) => connection,
            Err(error) => {
                self.reconnect.failed(&error);
                self.app.set_offline(Some(error.to_string()));
                return;
            }
        };
        match driver.restore_watches(self.app.thread).await {
            Ok(RestoredWatches { workspace, thread }) => {
                self.app.set_offline(None);
                self.app.on_change(Change::WorkspaceSnapshot(workspace));
                let restored = thread.as_ref().map(|(thread, _)| *thread);
                if let Some((thread, state)) = thread {
                    self.app.on_change(Change::ThreadSnapshot { thread, state });
                }
                self.driver = Some(driver);
                self.content = Some(content);
                if let Some(thread) = restored
                    && let Some(driver) = &mut self.driver
                    && let Ok(Some(change)) = driver.watch_git(thread).await
                {
                    self.app.on_change(change);
                }
            }
            Err(error) => {
                self.reconnect.failed(&error);
                self.app.set_offline(Some(error.to_string()));
            }
        }
    }
}

/// Pulls the next notification, or waits forever while offline.
async fn recv(driver: Option<&mut Driver>) -> Option<Incoming> {
    match driver {
        Some(driver) => driver.recv().await,
        None => std::future::pending().await,
    }
}

const fn job_action(job: &Job) -> &'static str {
    match job {
        Job::Launch { .. } => "launch",
        Job::Send { .. } => "send",
        Job::Stop(_) => "interrupt",
        Job::Answer(_) => "answer",
        Job::Configure(_) => "change the setting",
        Job::Retitle(_) => "rename",
        Job::Harnesses => "list harnesses",
        Job::Files { .. } => "search files",
        Job::Resume(_) => "continue",
        Job::Triage(_) => "update the thread",
        Job::Delete(_) => "delete the thread",
        Job::Move(_) => "move the thread",
        Job::Worktrees { .. } => "list worktrees",
        Job::Search(_) => "search",
        Job::CancelTask(_) => "cancel the task",
        Job::Diff(_) => "read the diff",
        Job::SaveDraft(_) => "save the draft",
        Job::DeleteDraft(_) => "discard the draft",
        Job::History { .. } => "load earlier history",
        Job::Hydrate { .. } => "fetch the full entry",
    }
}

/// The outcome of a job that could not run. A failed fetch still reports back,
/// so the entry remains displayed trimmed.
const fn failure(job: &Job, error: String) -> Outcome {
    match job {
        Job::Hydrate { thread, entry, .. } => Outcome::Hydrated {
            thread: *thread,
            entry: *entry,
            data: Err(error),
        },
        job => Outcome::Failed {
            action: job_action(job),
            error,
        },
    }
}

/// Reads an entry's full stored JSON over the content channel.
async fn hydrate(
    content: Option<ContentClient>,
    thread: ThreadId,
    payload: EntryId,
) -> Result<Box<EntryData>, String> {
    let content = content.ok_or("the content channel is not connected")?;
    let limit = usize::try_from(limits::AUTO_HYDRATE_ENTRY_BYTES).unwrap_or(usize::MAX);
    let bytes = content
        .get_entry(thread, payload, limit)
        .await
        .map_err(|error| error.to_string())?;
    serde_json::from_slice::<EntryData>(&bytes)
        .map(Box::new)
        .map_err(|error| error.to_string())
}

async fn execute(client: Client, content: Option<ContentClient>, job: Job) -> Outcome {
    let action = job_action(&job);
    let result = match job {
        Job::Launch {
            mut launch,
            register,
        } => {
            async {
                if let Some(path) = register {
                    let project = client.request(&CreateProject { path, name: None }).await?;
                    launch.placement.project = Some(project.project.path);
                }
                client.request(&*launch).await.map(Outcome::Launched)
            }
            .await
        }
        Job::Send { thread, prompt } => {
            let send = viz_client::protocol::SendInput {
                thread,
                prompt,
                request_id: None,
            };
            done(&client, &send).await
        }
        Job::Stop(thread) => done(&client, &StopThread { thread, run: None }).await,
        Job::Answer(answer) => done(&client, &answer).await,
        Job::Configure(configure) => done(&client, &configure).await,
        Job::Retitle(update) => done(&client, &update).await,
        Job::Harnesses => client
            .request(&ListHarnesses {})
            .await
            .map(|list| Outcome::Harnesses(list.harnesses)),
        Job::Files {
            root,
            query,
            generation,
        } => client
            .request(&SearchFiles {
                root,
                query,
                limit: Some(app::FILE_LIMIT),
            })
            .await
            .map(|list| Outcome::Files {
                generation,
                files: list.files,
            }),
        Job::SaveDraft(save) => done(&client, save.as_ref()).await,
        Job::DeleteDraft(delete) => done(&client, &delete).await,
        Job::Diff(thread) => client
            .request(&ReadGitDiff { thread })
            .await
            .map(|diff| Outcome::Diff { thread, diff }),
        Job::History { thread, before } => client
            .request(&ListEntries {
                thread,
                anchor: EntryAnchor::Before { entry: before },
                limit: Some(limits::MAX_PAGE_LIMIT),
            })
            .await
            .map(|page| Outcome::History {
                thread,
                before,
                page,
            }),
        // A failed fetch is reported in the outcome, leaving the entry trimmed.
        Job::Hydrate {
            thread,
            entry,
            payload,
        } => Ok(Outcome::Hydrated {
            thread,
            entry,
            data: hydrate(content, thread, payload).await,
        }),
        Job::Resume(thread) => done(&client, &ResumeThread { thread }).await,
        Job::Triage(triage) => done(&client, &triage).await,
        Job::Delete(delete) => done(&client, &delete).await,
        Job::Move(move_thread) => client.request(&move_thread).await.map(Outcome::Moved),
        Job::Worktrees { project } => client
            .request(&ListWorktrees { project })
            .await
            .map(|list| Outcome::Worktrees(list.worktrees)),
        Job::Search(query) => client
            .request(&SearchThreads {
                query: query.clone(),
                limit: Some(SEARCH_LIMIT),
            })
            .await
            .map(|found| Outcome::Search {
                query,
                hits: found.hits,
            }),
        Job::CancelTask(cancel) => done(&client, &cancel).await,
    };
    result.unwrap_or_else(|error| Outcome::Failed {
        action,
        error: error.to_string(),
    })
}

/// Sends a request whose response the app does not need.
async fn done<M: Method>(client: &Client, params: &M) -> Result<Outcome, Error> {
    client.request(params).await.map(|_| Outcome::Done)
}

/// Waits until `deadline`, or forever without one.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}
