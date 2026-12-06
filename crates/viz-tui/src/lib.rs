//! viz's terminal client: a coding agent on one thread at a time, rendered
//! inline. The `viz` binary runs it as `viz tui`.
//!
//! [`app`] holds the state and decides what to do, [`view`] lays out the
//! document, and [`terminal`] writes differential frames. This module connects
//! them to the client library: it executes effects as requests, feeds server
//! changes back, and reconnects after the connection drops.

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
use ratatui::text::Line;
use tokio::sync::mpsc;
use viz_client::{
    Client, Endpoint, Error, SessionEvent, SessionHandle,
    core::{Change, SessionId, ThreadWatch, Ticket, WatchPhase},
    placement,
    protocol::{
        EntryAnchor, EntryData, EntryId, GitFailure, HarnessOptions, HarnessRequestId,
        ListBranches, ListEntries, ListEnvironments, ListHarnessSessions, ListHarnesses,
        ListWorktrees, Method, ReadGitDiff, RemoveQueuedInput, SearchFiles, SearchThreads,
        StopThread, ThreadId, limits,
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

/// Why the TUI stopped.
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error(transparent)]
    Connect(#[from] Error),
    #[error("{0}")]
    Fatal(String),
    #[error("driving the terminal")]
    Terminal(#[from] std::io::Error),
}

/// Why the external editor could not edit a prompt.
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

/// Connects, then runs the TUI until the user quits.
///
/// # Errors
///
/// Returns an error if the first connection fails or the terminal cannot be
/// driven.
pub async fn run(start: Start) -> Result<(), TuiError> {
    let (send_event, mut events) = mpsc::unbounded_channel();
    let handle = SessionHandle::start(start.endpoint, start.thread, move |event| {
        let _ = send_event.send(event);
    });
    let SessionEvent::Connected {
        session,
        hello,
        same_host,
        environments,
        harnesses,
        workspace,
        thread: watched,
    } = initial_connection(&mut events).await?
    else {
        unreachable!("initial connection returned an unrelated event")
    };
    let mut settings = start.settings;
    let (project, register) = placement::resolve(
        &workspace.state.projects,
        &start.cwd,
        settings.project.as_deref(),
        same_host,
    );
    settings.project = project;
    settings.register = register;
    let thread = start.thread.or_else(|| {
        start
            .resume_latest
            .then(|| placement::latest(&workspace.state.threads, settings.project.as_deref()))
            .flatten()
    });
    let context = Context {
        same_host,
        hostname: rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned(),
        environment: hello.environment,
        cwd: start.cwd,
    };
    let mut app = App::new(context, settings);
    app.editor.load_history(history::load());
    app.on_change(Change::WorkspaceSnapshot(workspace));
    if start.resume_latest && thread.is_none() {
        app.say(Line::styled(
            "No earlier thread here; starting a new one",
            theme::dim(),
        ));
    }
    app.open(thread, start.pick);
    let generation = app.next_harness_generation();
    app.on_outcome(Outcome::Harnesses {
        generation,
        harnesses,
    });
    app.on_outcome(Outcome::Environments(environments));
    let watch = watched.as_ref().map_or(WatchPhase::Closed, |(thread, _)| {
        WatchPhase::Live(ThreadWatch {
            thread: *thread,
            generation: Ticket::default(),
        })
    });
    if let Some((thread, state)) = watched {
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
        handle,
        events,
        active: Some(session),
        watch,
        tickets: Ticket::default(),
    }
    .run()
    .await;
    let final_rows = view::final_transcript(&mut app, terminal.width());
    terminal.leave(final_rows, &app.farewell())?;
    result
}

async fn initial_connection(
    events: &mut mpsc::UnboundedReceiver<SessionEvent>,
) -> Result<SessionEvent, TuiError> {
    while let Some(event) = events.recv().await {
        match event {
            SessionEvent::Connected { .. } => return Ok(event),
            SessionEvent::Disconnected { error, .. } => return Err(error.into()),
            SessionEvent::Fatal(detail) => return Err(TuiError::Fatal(detail)),
            _ => {}
        }
    }
    Err(Error::Closed("the session ended".into()).into())
}

struct Session<'a> {
    app: &'a mut App,
    terminal: &'a mut Terminal,
    handle: SessionHandle,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    active: Option<SessionId>,
    /// The thread watch whose changes apply.
    watch: WatchPhase,
    /// Issues watch generations.
    tickets: Ticket,
}

/// Whether `change`, tagged with watch `generation`, belongs to the current
/// watch; a baseline for the requested watch makes it current.
fn is_current(watch: &mut WatchPhase, change: &Change, generation: Ticket) -> bool {
    match change {
        Change::ThreadSnapshot { thread, .. } | Change::Thread { thread, .. } => {
            let baseline = matches!(change, Change::ThreadSnapshot { .. });
            watch.accept(
                ThreadWatch {
                    thread: *thread,
                    generation,
                },
                baseline,
            )
        }
        Change::ThreadRemoved { thread } => watch.remove(ThreadWatch {
            thread: *thread,
            generation,
        }),
        Change::Git { .. } => watch.latest().map(|watch| watch.generation) == Some(generation),
        Change::WorkspaceSnapshot(_) | Change::Workspace { .. } | Change::Harnesses => true,
    }
}

impl Session<'_> {
    async fn run(mut self) -> Result<(), TuiError> {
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
                            error: viz_client::report(&error),
                        }),
                    }
                    continue;
                }
                if matches!(effect, Effect::PasteClipboard) {
                    // Drop the event stream briefly so OSC 5522 can read any
                    // terminal clipboard response cleanly if local clipboard
                    // isn't available.
                    drop(events);
                    let remaining = self.app.remaining_attachment_bytes();
                    let same_host = self.app.ctx.same_host;
                    let content = attachments::read_clipboard(remaining, same_host).await;
                    events = EventStream::new();
                    self.app.on_clipboard(content);
                    self.app.track_draft();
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
            let animating = self.app.animating();
            tokio::select! {
                event = events.next() => match event {
                    Some(Ok(event)) => self.event(event),
                    Some(Err(error)) => return Err(error.into()),
                    None => return Ok(()),
                },
                incoming = self.events.recv() => {
                    self.session_event(incoming.ok_or_else(|| Error::Closed("the session ended".into()))?);
                }
                Some((session, outcome)) = outcomes.recv() => {
                    if self.active == Some(session) {
                        self.app.on_outcome(outcome);
                    }
                }
                _ = tick.tick(), if animating => self.app.frame = self.app.frame.wrapping_add(1),
                () = tokio::time::sleep(FRAME.saturating_sub(drawn.elapsed())), if dirty => {}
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
    async fn effect(
        &mut self,
        effect: Effect,
        outcomes: &mpsc::UnboundedSender<(SessionId, Outcome)>,
    ) -> bool {
        match effect {
            Effect::Quit => {
                self.save_draft_before_quit().await;
                return true;
            }
            Effect::Watch(thread) => self.watch(thread),
            Effect::Unwatch => {
                self.watch = WatchPhase::Closed;
                self.handle.unwatch_thread();
                self.handle.unwatch_git();
            }
            Effect::Remember(text) => history::append(&text),
            // Handled by the run loop, which owns the input stream.
            Effect::Edit(_) | Effect::PasteClipboard => {}
            Effect::SwitchEnvironment(environment) => {
                self.active = None;
                self.watch = WatchPhase::Closed;
                self.app
                    .reset_for_environment(&environment, false, None, false);
                self.handle.switch_environment(environment, None);
            }
            Effect::Job(job) => match self
                .handle
                .live()
                .filter(|live| self.active == Some(live.session))
            {
                Some(live) => {
                    let outcomes = outcomes.clone();
                    tokio::spawn(async move {
                        let outcome = execute(live.client, job).await;
                        let _ = outcomes.send((live.session, outcome));
                    });
                }
                None if matches!(job, Job::ReadDraft(_) | Job::WriteDraft(_)) => {}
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
        let Some(live) = self
            .handle
            .live()
            .filter(|live| self.active == Some(live.session))
        else {
            return;
        };
        let Some(job) = self.app.draft_job() else {
            return;
        };
        let save = execute(live.client, job);
        if let Ok(
            Outcome::Failed { error, .. } | Outcome::Draft(app::DraftOutcome::Failed { error, .. }),
        ) = tokio::time::timeout(Duration::from_secs(2), save).await
        {
            tracing::warn!(%error, "couldn't save the draft before quitting");
        }
    }

    /// Edits `text` in `$VISUAL` or `$EDITOR` (default `vi`), returning the
    /// result, or `None` if the editor failed. The connection keeps running
    /// while the editor is open.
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

    fn watch(&mut self, thread: ThreadId) {
        let watch = match self.watch.latest() {
            Some(watch) if watch.thread == thread => watch,
            _ => {
                let watch = ThreadWatch {
                    thread,
                    generation: self.tickets.next(),
                };
                self.watch.begin(watch);
                self.handle.watch_thread(thread, watch.generation);
                watch
            }
        };
        self.handle.watch_git(thread, watch.generation);
    }

    /// Whether `change`, tagged with watch `generation`, belongs to the
    /// current watch; a baseline for the requested watch makes it current.
    fn is_current(&mut self, change: &Change, generation: Ticket) -> bool {
        is_current(&mut self.watch, change, generation)
    }

    fn session_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Connected {
                session,
                hello,
                same_host,
                environments,
                harnesses,
                workspace,
                thread,
            } if self.app.ctx.environment == hello.environment => {
                self.active = Some(session);
                self.app.set_offline(None);
                self.app.ctx.same_host = same_host;
                self.watch = thread.as_ref().map_or(WatchPhase::Closed, |(thread, _)| {
                    WatchPhase::Live(ThreadWatch {
                        thread: *thread,
                        generation: Ticket::default(),
                    })
                });
                if self.app.thread.is_none() && self.app.settings.project.is_none() {
                    let (project, register) = placement::resolve(
                        &workspace.state.projects,
                        &self.app.ctx.cwd,
                        None,
                        same_host,
                    );
                    self.app.settings.project = project;
                    self.app.settings.register = register;
                }
                self.app.retry_draft_writes();
                self.app.on_change(Change::WorkspaceSnapshot(workspace));
                let generation = self.app.next_harness_generation();
                self.app.on_outcome(Outcome::Harnesses {
                    generation,
                    harnesses,
                });
                self.app.on_outcome(Outcome::Environments(environments));
                if let Some((thread, state)) = thread {
                    self.app.on_change(Change::ThreadSnapshot { thread, state });
                }
                if let Some(selected) = self.app.thread {
                    self.watch(selected);
                } else if self.watch.latest().is_some() {
                    self.watch = WatchPhase::Closed;
                    self.handle.unwatch_thread();
                }
            }
            SessionEvent::Change {
                session,
                generation,
                change,
            } if self.active == Some(session) => {
                let current = self.is_current(&change, generation);
                if current {
                    self.app.on_change(change);
                }
            }
            SessionEvent::WatchThreadFailed {
                session,
                thread,
                generation,
                error,
                ..
            } if self.active == Some(session)
                && self.watch.fail(ThreadWatch { thread, generation }) =>
            {
                let previous = self.watch.live().map(|watch| watch.thread);
                self.app.on_outcome(Outcome::Failed {
                    action: "open the thread",
                    error: viz_client::report(&error),
                });
                if self.app.thread == Some(thread) {
                    if let Some(previous) = previous {
                        // The view discarded its old transcript, so request it
                        // again.
                        self.watch = WatchPhase::Closed;
                        self.app.open(Some(previous), false);
                    } else {
                        self.app.start_new("── new thread ──");
                    }
                }
            }
            SessionEvent::WatchGitFailed { error, .. } => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "couldn't watch the checkout"
                );
            }
            SessionEvent::Disconnected { error, .. } => {
                self.app.set_offline(Some(viz_client::report(&error)));
            }
            SessionEvent::Fatal(detail) => self.app.set_offline(Some(detail)),
            _ => {}
        }
    }
}

const fn job_action(job: &Job) -> &'static str {
    match job {
        Job::Submit { .. } => "submit",
        Job::Stop(_) => "interrupt",
        Job::Answer(_) => "answer",
        Job::RequestBody { .. } => "load the question",
        Job::Configure(_) => "change the setting",
        Job::Retitle(_) => "rename",
        Job::Harnesses { .. } => "list harnesses",
        Job::HarnessOptions { .. } => "load model options",
        Job::Environments => "list environments",
        Job::Files { .. } => "search files",
        Job::Resume(_) => "continue",
        Job::Triage(_) => "update the thread",
        Job::Delete(_) => "delete the thread",
        Job::Move(_) => "move the thread",
        Job::Worktrees { .. } => "list worktrees",
        Job::Branches { .. } => "list branches",
        Job::RemoveWorktree(_) => "remove the worktree",
        Job::HarnessSessions { .. } => "list saved sessions",
        Job::ImportSession(_) => "import the session",
        Job::Search(_) => "search",
        Job::CancelChild(_) => "cancel the task",
        Job::Diff(_) => "read the diff",
        Job::Unqueue { edit: true, .. } => "edit the queued message",
        Job::Unqueue { edit: false, .. } => "remove the queued message",
        Job::ReadDraft(_) => "load the draft",
        Job::WriteDraft(write) if write.draft.is_none() => "discard the draft",
        Job::WriteDraft(_) => "save the draft",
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
        Job::RequestBody { thread, request } => Outcome::RequestBody {
            thread: *thread,
            request: *request,
            body: Err(error),
        },
        job => Outcome::Failed {
            action: job_action(job),
            error,
        },
    }
}

/// Reads an entry's full stored JSON over the content channel.
async fn hydrate(
    client: &Client,
    thread: ThreadId,
    payload: EntryId,
) -> Result<(u64, Box<EntryData>), String> {
    let limit = usize::try_from(limits::AUTO_HYDRATE_ENTRY_BYTES).unwrap_or(usize::MAX);
    let (rev, bytes) = client
        .get_entry_revisioned(thread, payload, limit)
        .await
        .map_err(|error| viz_client::report(&error))?;
    serde_json::from_slice::<EntryData>(&bytes)
        .map(|data| (rev, Box::new(data)))
        .map_err(|error| viz_client::report(&error))
}

async fn unqueue(
    client: &Client,
    thread: ThreadId,
    run: viz_client::protocol::RunId,
    edit: bool,
) -> Result<Outcome, Error> {
    let input = client.request(&RemoveQueuedInput { thread, run }).await?;
    Ok(Outcome::Unqueued {
        thread,
        input,
        edit,
    })
}

async fn request_body(
    client: &Client,
    thread: ThreadId,
    request: HarnessRequestId,
) -> Result<Outcome, Error> {
    client
        .get_request_body(thread, request)
        .await
        .map(|body| Outcome::RequestBody {
            thread,
            request,
            body: Ok(body),
        })
}

async fn execute(client: Client, job: Job) -> Outcome {
    let action = job_action(&job);
    let result = match job {
        Job::Submit {
            id,
            submission,
            attachments,
        } => Ok(Outcome::Submitted {
            outcome: submission.submit(&client, id.clone(), &attachments).await,
            id,
        }),
        Job::Stop(thread) => {
            done(
                &client,
                &StopThread {
                    thread,
                    scope: viz_client::protocol::StopScope::Turn,
                    request_id: None,
                },
            )
            .await
        }
        Job::Answer(answer) => done(&client, &answer).await,
        Job::RequestBody { thread, request } => request_body(&client, thread, request).await,
        Job::Configure(configure) => done(&client, &configure).await,
        Job::Retitle(update) => done(&client, &update).await,
        Job::Harnesses { generation } => {
            client
                .request(&ListHarnesses {})
                .await
                .map(|list| Outcome::Harnesses {
                    generation,
                    harnesses: list.harnesses,
                })
        }
        Job::HarnessOptions {
            generation,
            harness,
            model,
        } => harness_options(&client, generation, harness, model).await,
        Job::Environments => client
            .request(&ListEnvironments {})
            .await
            .map(|list| Outcome::Environments(list.environments)),
        Job::Files {
            root,
            query,
            generation,
        } => search_files(&client, root, query, generation).await,
        Job::ReadDraft(draft) => client
            .request(&viz_client::protocol::ReadDraft { draft })
            .await
            .map(|body| Outcome::Draft(app::DraftOutcome::Read { draft, body })),
        Job::WriteDraft(write) => return write_draft(&client, write, action).await,
        Job::Unqueue { thread, run, edit } => unqueue(&client, thread, run, edit).await,
        Job::Diff(thread) => client
            .request(&ReadGitDiff { thread })
            .await
            .map(|diff| Outcome::Diff { thread, diff }),
        Job::History { thread, before } => load_history(&client, thread, before).await,
        // A failed fetch is reported in the outcome, leaving the entry trimmed.
        Job::Hydrate { thread, entry } => Ok(Outcome::Hydrated {
            thread,
            entry,
            data: hydrate(&client, thread, entry).await,
        }),
        Job::Resume(resume) => done(&client, &resume).await,
        Job::Triage(triage) => done(&client, &triage).await,
        Job::Delete(delete) => done(&client, &delete).await,
        Job::Move(move_thread) => client.request(&move_thread).await.map(Outcome::Moved),
        Job::Worktrees { project } => client
            .request(&ListWorktrees { project })
            .await
            .map(|list| Outcome::Worktrees(list.worktrees)),
        Job::Branches { project } => list_all_branches(&client, project).await,
        Job::RemoveWorktree(remove) => remove_worktree(&client, remove).await,
        Job::HarnessSessions {
            harness,
            project,
            cursor,
        } => harness_sessions(&client, harness, project, cursor).await,
        Job::ImportSession(import) => client.request(&import).await.map(Outcome::Imported),
        Job::Search(query) => search_threads(&client, query).await,
        Job::CancelChild(cancel) => done(&client, &cancel).await,
    };
    result.unwrap_or_else(|error| Outcome::Failed {
        action,
        error: viz_client::report(&error),
    })
}

async fn write_draft(
    client: &Client,
    write: viz_client::core::DraftWrite,
    action: &'static str,
) -> Outcome {
    let (draft, ticket) = (write.id, write.ticket);
    Outcome::Draft(match viz_client::core::write_draft(client, write).await {
        Ok(revision) => app::DraftOutcome::Saved {
            draft,
            ticket,
            revision,
        },
        Err(Error::Closed(_)) => return Outcome::Done,
        Err(error) => app::DraftOutcome::Failed {
            draft,
            ticket,
            action,
            error: viz_client::report(&error),
        },
    })
}

async fn harness_options(
    client: &Client,
    generation: u64,
    harness: String,
    model: String,
) -> Result<Outcome, Error> {
    client
        .request(&HarnessOptions { harness, model })
        .await
        .map(|res| Outcome::HarnessOptions {
            generation,
            harness: res.harness,
        })
}

async fn search_files(
    client: &Client,
    root: viz_client::protocol::FileRoot,
    query: String,
    generation: u64,
) -> Result<Outcome, Error> {
    client
        .request(&SearchFiles {
            root,
            query,
            limit: Some(app::FILE_LIMIT),
        })
        .await
        .map(|list| Outcome::Files {
            generation,
            files: list.files,
        })
}

async fn load_history(
    client: &Client,
    thread: ThreadId,
    before: EntryId,
) -> Result<Outcome, Error> {
    client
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
        })
}

async fn harness_sessions(
    client: &Client,
    harness: String,
    project: Option<String>,
    cursor: Option<String>,
) -> Result<Outcome, Error> {
    let append = cursor.is_some();
    client
        .request(&ListHarnessSessions {
            harness: harness.clone(),
            project,
            cursor,
        })
        .await
        .map(|res| Outcome::HarnessSessions {
            harness,
            supported: res.supported,
            sessions: res.sessions,
            next: res.next,
            append,
        })
}

async fn search_threads(client: &Client, query: String) -> Result<Outcome, Error> {
    client
        .request(&SearchThreads {
            query: query.clone(),
            limit: Some(SEARCH_LIMIT),
        })
        .await
        .map(|found| Outcome::Search {
            query,
            hits: found.hits,
        })
}

async fn list_all_branches(client: &Client, project: String) -> Result<Outcome, Error> {
    let mut branches = Vec::new();
    let mut default = None;
    let mut offset = Some(0);
    while let Some(next_offset) = offset {
        let page = client
            .request(&ListBranches {
                project: project.clone(),
                query: None,
                offset: Some(next_offset),
                limit: Some(200),
            })
            .await?;
        if default.is_none() {
            default = page.default;
        }
        branches.extend(page.branches);
        offset = page.next;
    }
    Ok(Outcome::Branches { branches, default })
}

async fn remove_worktree(
    client: &Client,
    remove: viz_client::protocol::RemoveWorktree,
) -> Result<Outcome, Error> {
    let path = remove.path.clone();
    let force = remove.force;
    match client.request(&remove).await {
        Ok(_) => Ok(Outcome::WorktreeRemoved { path }),
        Err(Error::Rpc {
            git_failure: Some(GitFailure::Dirty),
            ..
        }) if !force => Ok(Outcome::WorktreeDirty { path }),
        Err(error) => Err(error),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_previous_watch_is_not_reopened_after_replacement_failure() {
        let mut tickets = Ticket::default();
        let deleted = ThreadWatch {
            thread: ThreadId::from_u128(1),
            generation: tickets.next(),
        };
        let replacement = ThreadWatch {
            thread: ThreadId::from_u128(2),
            generation: tickets.next(),
        };
        let mut phase = WatchPhase::Loading {
            requested: replacement,
            previous: Some(deleted),
        };

        assert!(is_current(
            &mut phase,
            &Change::ThreadRemoved {
                thread: deleted.thread,
            },
            deleted.generation,
        ));
        assert_eq!(phase.live(), None);
        assert!(phase.fail(replacement));
        assert!(matches!(phase, WatchPhase::Closed));
    }
}
