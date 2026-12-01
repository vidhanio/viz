//! The TUI's state and its response to input and server changes.
//!
//! The app never performs I/O. It records [`Effect`]s, which the run loop
//! executes against the client and answers with [`Outcome`]s, and it queues
//! scrollback output for the next frame.

use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use viz_client::{
    core::Change,
    protocol::{
        AccessMode, AnswerRequest, Body, CancelTask, ConfigureThread, DeleteThread, Entry,
        EntryData, EntryId, FileRoot, FileSearchKind, FileSearchMatch, ForkThread, Forked,
        FormValue, GitStatus, Harness, HarnessRequestId, LaunchThread, Launched, MoveThread, Moved,
        OptionValue, Placement, Prompt, PromptRef, RequestBody, RequestState, RunRequest,
        SearchHit, SendMode, SetThreadAccess, TaskId, ThreadChange, ThreadId, ThreadState,
        ThreadStatus, ThreadSummary, TranscriptEntry, TriageThread, UpdateThread, UsageCost,
        WorkspaceSnapshot, Worktree, WorktreeTarget, limits,
    },
};

mod agents;
mod command;
mod options;
mod requests;

pub use self::{
    agents::{Agent, Standing},
    requests::request_choices,
};
use super::{
    commands::{self, Candidate},
    editor::Editor,
    osc,
    picker::Picker,
    render,
    terminal::History,
    theme,
    transcript::Transcript,
};

/// The thread picker's title.
const THREADS: &str = "Threads";
/// How long the first Ctrl+C waits for a second one.
const QUIT_WINDOW: Duration = Duration::from_secs(1);
/// File matches offered for an `@` mention.
pub const FILE_LIMIT: u16 = 12;

/// Where the TUI runs and what it may assume about the server.
#[derive(Debug, Clone)]
pub struct Context {
    /// Whether the server shares this machine, so its paths are local.
    pub same_host: bool,
    /// This machine's host name, for working-directory reports.
    pub hostname: String,
    pub environment: String,
    pub cwd: PathBuf,
}

/// Choices for a thread that has not been launched yet.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// The project directory new threads run in.
    pub project: Option<String>,
    /// Whether `project` must be registered before the first launch.
    pub register: bool,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub access: Option<AccessMode>,
    pub title: Option<String>,
    /// The checkout to run in; `None` uses the workspace default.
    pub worktree: Option<WorktreeTarget>,
    /// Other harness options by id.
    pub options: BTreeMap<String, OptionValue>,
}

/// Work for the run loop.
#[derive(Debug)]
pub enum Effect {
    /// Watch a thread and its checkout.
    Watch(ThreadId),
    Unwatch,
    Job(Job),
    /// Save a submitted prompt to the history file.
    Remember(String),
    /// Edit this text in the user's editor, suspending the TUI.
    Edit(String),
    Quit,
}

/// A request the run loop sends on the app's behalf.
#[derive(Debug)]
pub enum Job {
    /// Registers `register` as a project if set, then launches.
    Launch {
        launch: Box<LaunchThread>,
        register: Option<String>,
    },
    Send {
        thread: ThreadId,
        prompt: Prompt,
        mode: Option<SendMode>,
    },
    Stop(ThreadId),
    Answer(AnswerRequest),
    Configure(ConfigureThread),
    Access(SetThreadAccess),
    Retitle(UpdateThread),
    Fork(ForkThread),
    Dequeue {
        thread: ThreadId,
        run: viz_client::protocol::RunId,
    },
    Harnesses,
    Files {
        root: FileRoot,
        query: String,
        generation: u64,
    },
    Resume(ThreadId),
    Triage(TriageThread),
    Delete(DeleteThread),
    Move(MoveThread),
    Worktrees {
        project: String,
    },
    Search(String),
    CancelTask(CancelTask),
    /// Fetches the full content of an entry trimmed on the control channel.
    Hydrate {
        thread: ThreadId,
        entry: EntryId,
        /// The stored row holding the content.
        payload: EntryId,
    },
}

/// A finished [`Job`].
#[derive(Debug)]
pub enum Outcome {
    Launched(Launched),
    Forked(Forked),
    Harnesses(Vec<Harness>),
    Files {
        generation: u64,
        files: Vec<FileSearchMatch>,
    },
    Moved(Moved),
    Hydrated {
        entry: EntryId,
        data: Result<Box<EntryData>, String>,
    },
    Worktrees(Vec<Worktree>),
    Search {
        query: String,
        hits: Vec<SearchHit>,
    },
    Done,
    Failed {
        action: &'static str,
        error: String,
    },
}

/// A modal list replacing the editor.
pub type Pick = Picker<Choice>;

/// What a picker row selects.
#[derive(Debug, Clone)]
pub enum Choice {
    Thread(ThreadId),
    /// A value for a harness option.
    Option {
        id: String,
        category: Option<String>,
        value: OptionValue,
    },
    /// An option to choose a value for.
    Setting(String),
    Access(AccessMode),
    Harness(String),
    Worktree(WorktreeTarget),
    Delete(ThreadId),
    Task(TaskId),
    CancelTask(TaskId),
    Cancel,
}

/// Suggestions under the editor.
#[derive(Debug)]
pub struct Completion {
    pub kind: CompletionKind,
    pub items: Vec<Suggestion>,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionKind {
    Command,
    File { range: std::ops::Range<usize> },
    Skill { range: std::ops::Range<usize> },
}

#[derive(Debug, Clone)]
pub struct Suggestion {
    pub label: String,
    pub detail: String,
    /// Text inserted in place of the token.
    pub insert: String,
    pub directory: bool,
    pub command: Option<Candidate>,
}

/// A completed reference in the prompt: the text after its sigil and what it
/// points to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mention {
    sigil: char,
    text: String,
    target: PromptRef,
}

/// An entry on its way to scrollback.
#[derive(Debug)]
pub struct Outgoing {
    pub entry: Entry,
    /// Whether its full content is still being fetched.
    pub waiting: bool,
}

/// Progress through answering the first pending request.
#[derive(Debug)]
pub struct Answering {
    pub request: HarnessRequestId,
    pub selected: usize,
    /// The question field being answered.
    pub field: usize,
    /// Choices toggled for a multi-select field.
    pub chosen: Vec<String>,
    pub values: BTreeMap<String, FormValue>,
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct App {
    pub ctx: Context,
    pub settings: Settings,
    pub workspace: Option<WorkspaceSnapshot>,
    pub harnesses: Vec<Harness>,
    pub thread: Option<ThreadId>,
    pub state: Option<ThreadState>,
    pub transcript: Transcript,
    pub editor: Editor,
    pub pick: Option<Pick>,
    pub completion: Option<Completion>,
    pub answering: Option<Answering>,
    pub options: render::Options,
    /// Completed `@file` and `$skill` references, turned into prompt
    /// references on submit.
    mentions: Vec<Mention>,
    /// The watched checkout's status.
    pub git: Option<GitStatus>,
    /// Final entries on their way to scrollback, in order.
    pub outbox: VecDeque<Outgoing>,
    files_generation: u64,
    /// Scrollback output for the next frame.
    pub history: Vec<History>,
    /// Position-independent sequences for the next frame.
    pub control: Vec<String>,
    effects: Vec<Effect>,
    /// A launch is in flight.
    pub launching: bool,
    /// The submitted prompt, shown until its entry arrives.
    pub pending_prompt: Option<String>,
    quit_armed: Option<Instant>,
    pub focused: bool,
    /// A finished or failed turn the user has not acted on.
    unseen: Option<osc::State>,
    reported: Option<osc::Status>,
    reported_agents: BTreeMap<String, osc::State>,
    reported_title: Option<String>,
    reported_cwd: Option<String>,
    /// Why the connection is down, while it is.
    pub offline: Option<String>,
    pub run_started: Option<Instant>,
    pub frame: usize,
    last_answer: Option<String>,
    pub cost: Option<UsageCost>,
    /// A short message in the footer, until it expires.
    pub notice: Option<(String, Instant)>,
    /// The prompt's text column, for mapping the editor to the screen.
    pub editor_width: u16,
}

impl App {
    pub fn new(ctx: Context, settings: Settings) -> Self {
        Self {
            ctx,
            settings,
            workspace: None,
            harnesses: Vec::new(),
            thread: None,
            state: None,
            transcript: Transcript::default(),
            editor: Editor::default(),
            pick: None,
            completion: None,
            answering: None,
            options: render::Options {
                thinking: false,
                tools: false,
            },
            mentions: Vec::new(),
            git: None,
            outbox: VecDeque::new(),
            files_generation: 0,
            history: Vec::new(),
            control: Vec::new(),
            effects: vec![Effect::Job(Job::Harnesses)],
            launching: false,
            pending_prompt: None,
            quit_armed: None,
            focused: true,
            unseen: None,
            reported: None,
            reported_agents: BTreeMap::new(),
            reported_title: None,
            reported_cwd: None,
            offline: None,
            run_started: None,
            frame: 0,
            last_answer: None,
            cost: None,
            notice: None,
            editor_width: 80,
        }
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// Whether the spinner and elapsed time need regular frames.
    pub fn animating(&self) -> bool {
        self.working() || self.launching || self.offline.is_some() || self.active_agents() > 0
    }

    pub fn working(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.status == ThreadStatus::Working)
    }

    pub fn summary(&self) -> Option<&ThreadSummary> {
        let thread = self.thread?;
        self.workspace
            .as_ref()?
            .threads
            .iter()
            .find(|summary| summary.id == thread)
    }

    pub fn title(&self) -> Option<&str> {
        self.summary()
            .map(|summary| summary.title.as_str())
            .or(self.settings.title.as_deref())
    }

    /// The first unanswered request of the current thread.
    pub fn request(&self) -> Option<&RunRequest> {
        self.state
            .as_ref()?
            .requests
            .iter()
            .find(|request| matches!(request.state, RequestState::Pending))
    }

    /// The harness a new thread would use.
    pub fn harness(&self) -> Option<&Harness> {
        let id = self
            .state
            .as_ref()
            .map(|state| state.harness.as_str())
            .or(self.settings.harness.as_deref());
        id.map_or_else(
            || {
                self.harnesses
                    .iter()
                    .find(|harness| harness.default)
                    .or_else(|| self.harnesses.first())
            },
            |id| self.harnesses.iter().find(|harness| harness.id == id),
        )
    }

    // ----- Server input -------------------------------------------------

    /// Starts on a thread, or opens the thread picker.
    pub fn open(&mut self, thread: Option<ThreadId>, pick: bool) {
        if let Some(thread) = thread {
            self.switch_to(thread, None);
        } else if pick {
            self.open_threads();
        }
    }

    pub fn on_change(&mut self, change: Change) {
        match change {
            Change::WorkspaceSnapshot(snapshot) => {
                self.workspace = Some(snapshot.state);
                if self.pick.as_ref().is_some_and(|pick| pick.title == THREADS) {
                    self.open_threads();
                }
            }
            Change::Workspace { changes, .. } => {
                if let Some(workspace) = &mut self.workspace {
                    for change in changes {
                        workspace.apply(change);
                    }
                }
            }
            Change::ThreadSnapshot { thread, state } if Some(thread) == self.thread => {
                let state = *state;
                self.transcript
                    .baseline(state.page.entries, state.state.live.clone());
                self.set_state(state.state);
            }
            Change::Thread { thread, change } if Some(thread) == self.thread => match change {
                ThreadChange::Append(entries) => self.transcript.append(entries),
                ThreadChange::State(state) => self.set_state(*state),
                ThreadChange::Live(delta) => self.transcript.live(delta),
            },
            Change::Git { thread, status } if Some(thread) == self.thread => self.git = status,
            Change::Harnesses => self.effects.push(Effect::Job(Job::Harnesses)),
            Change::ThreadSnapshot { .. } | Change::Thread { .. } | Change::Git { .. } => {}
        }
        self.write_ready();
    }

    pub fn on_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Launched(launched) => {
                self.launching = false;
                self.settings.register = false;
                self.thread = Some(launched.thread);
                self.state = None;
                self.transcript.reset();
                self.outbox.clear();
                self.effects.push(Effect::Watch(launched.thread));
            }
            Outcome::Forked(forked) => {
                self.say(Line::styled("Forked into a new thread", theme::dim()));
                // A fork keeps its source's title.
                let title = self.title().map(str::to_owned);
                self.switch_to(forked.thread, title);
                if let Some(prompt) = forked.prompt {
                    self.editor.set_text(prompt.display_text());
                }
            }
            Outcome::Harnesses(harnesses) => self.harnesses = harnesses,
            Outcome::Files { generation, files } => {
                if generation == self.files_generation
                    && let Some((range, _)) = self.editor.token('@')
                {
                    let items: Vec<Suggestion> = files
                        .into_iter()
                        .map(|file| {
                            let directory = file.kind == FileSearchKind::Directory;
                            let path = if directory {
                                format!("{}/", file.path.trim_end_matches('/'))
                            } else {
                                file.path
                            };
                            Suggestion {
                                label: path.clone(),
                                detail: String::new(),
                                insert: format!("@{path} "),
                                directory,
                                command: None,
                            }
                        })
                        .collect();
                    self.completion = (!items.is_empty()).then_some(Completion {
                        kind: CompletionKind::File { range },
                        items,
                        selected: 0,
                    });
                }
            }
            Outcome::Moved(moved) => {
                let place = moved
                    .worktree
                    .and_then(|worktree| worktree.branch)
                    .map_or_else(
                        || "the project checkout".to_owned(),
                        |branch| format!("⎇ {branch}"),
                    );
                self.say(Line::styled(format!("Moved to {place}"), theme::dim()));
            }
            Outcome::Hydrated { entry, data } => self.hydrated(entry, data),
            Outcome::Worktrees(worktrees) => self.pick_worktree(&worktrees),
            Outcome::Search { query, hits } => self.pick_search(&query, hits),
            Outcome::Done => {}
            Outcome::Failed { action, error } => {
                if action == "launch" {
                    self.launching = false;
                    if let Some(prompt) = self.pending_prompt.take()
                        && self.editor.is_empty()
                    {
                        self.editor.set_text(prompt);
                    }
                }
                self.say(Line::styled(
                    format!("✗ Couldn’t {action}: {error}"),
                    theme::error(),
                ));
            }
        }
    }

    pub fn set_offline(&mut self, reason: Option<String>) {
        self.offline = reason;
    }

    fn set_state(&mut self, state: ThreadState) {
        let was = self.state.as_ref().map(|state| state.status);
        match (was, state.status) {
            (Some(ThreadStatus::Working), ThreadStatus::Idle) => {
                self.unseen = Some(osc::State::Done);
                self.notify("finished");
            }
            (_, ThreadStatus::Failed) if was != Some(ThreadStatus::Failed) => {
                self.unseen = Some(osc::State::Error);
                if was.is_some() {
                    self.notify("failed");
                }
            }
            (_, ThreadStatus::Working) => self.unseen = None,
            _ => {}
        }
        if state.status == ThreadStatus::Working {
            self.run_started.get_or_insert_with(Instant::now);
        } else {
            self.run_started = None;
        }
        self.state = Some(state);
        let pending = self.request().map(|request| request.id);
        if pending.as_ref() != self.answering.as_ref().map(|answering| &answering.request) {
            self.answering = pending.map(|request| Answering {
                request,
                selected: 0,
                field: 0,
                chosen: Vec::new(),
                values: BTreeMap::new(),
                error: None,
            });
            if self.answering.is_some() {
                self.notify("needs you");
            }
        }
    }

    /// Queues the entries that are final for scrollback. An entry the server
    /// trimmed for the control channel waits for its full content when that
    /// is small enough to fetch without asking, and later entries wait
    /// behind it, because scrollback cannot be rewritten.
    fn write_ready(&mut self) {
        for ready in self.transcript.drain_ready() {
            let waiting = self.thread.is_some_and(|thread| {
                let fetch = ready
                    .entry
                    .full
                    .is_some_and(|size| size <= limits::AUTO_HYDRATE_ENTRY_BYTES);
                if fetch {
                    self.effects.push(Effect::Job(Job::Hydrate {
                        thread,
                        entry: ready.entry.id,
                        payload: ready.payload,
                    }));
                }
                fetch
            });
            self.outbox.push_back(Outgoing {
                entry: ready.entry,
                waiting,
            });
        }
        self.flush_outbox();
    }

    /// Writes the queued entries up to the first still waiting.
    fn flush_outbox(&mut self) {
        while self
            .outbox
            .front()
            .is_some_and(|outgoing| !outgoing.waiting)
        {
            if let Some(outgoing) = self.outbox.pop_front() {
                self.write_entry(&outgoing.entry);
            }
        }
    }

    /// Replaces a queued entry with its full content, or writes it trimmed if
    /// the fetch failed.
    fn hydrated(&mut self, entry: EntryId, data: Result<Box<EntryData>, String>) {
        let Some(outgoing) = self
            .outbox
            .iter_mut()
            .find(|outgoing| outgoing.entry.id == entry)
        else {
            return;
        };
        outgoing.waiting = false;
        match data {
            Ok(data) => {
                let complete = match (*data, &mut outgoing.entry.data) {
                    (
                        EntryData::ToolUpdate { record, .. },
                        EntryData::Transcript(TranscriptEntry {
                            body: Body::Tool(tool),
                            ..
                        }),
                    ) => {
                        *tool = record;
                        true
                    }
                    (EntryData::ToolUpdate { .. }, _) => false,
                    (data, current) => {
                        *current = data;
                        true
                    }
                };
                if complete {
                    outgoing.entry.full = None;
                }
            }
            Err(error) => tracing::debug!(%error, "couldn't fetch a full entry"),
        }
        self.flush_outbox();
    }

    fn write_entry(&mut self, entry: &Entry) {
        let lines = render::entry(entry, self.options);
        match &entry.data {
            EntryData::Prompt { .. } => {
                self.pending_prompt = None;
                self.history.push(History::Lines(vec![Line::default()]));
                self.history
                    .push(History::Raw(osc::mark(osc::Mark::PromptStart)));
                self.history.push(History::Lines(lines));
                self.history
                    .push(History::Raw(osc::mark(osc::Mark::OutputStart)));
                // A prompt mark tells the terminal a new prompt began, which
                // drops working and blocked status records.
                self.reported = None;
                self.reported_agents.clear();
                return;
            }
            EntryData::Run(end) => {
                if let Some(answer) = &end.answer {
                    self.last_answer = Some(answer.clone());
                }
                if let Some(cost) = end.usage.as_ref().and_then(|usage| usage.cost.clone()) {
                    self.cost = Some(cost);
                }
                if !lines.is_empty() {
                    self.history.push(History::Lines(vec![Line::default()]));
                    self.history.push(History::Lines(lines));
                }
                self.history
                    .push(History::Raw(osc::mark(osc::Mark::TurnEnd)));
                return;
            }
            EntryData::Transcript(transcript) => {
                if let viz_client::protocol::Body::Text(segment) = &transcript.body {
                    self.last_answer = Some(segment.text.clone());
                }
            }
            _ => {}
        }
        if !lines.is_empty() {
            self.history.push(History::Lines(vec![Line::default()]));
            self.history.push(History::Lines(lines));
        }
    }

    /// Writes a line of the TUI's own to scrollback.
    pub fn say(&mut self, line: Line<'static>) {
        self.history
            .push(History::Lines(vec![Line::default(), line]));
    }

    fn flash(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn notify(&mut self, what: &str) {
        if !self.focused {
            let title = self.title().unwrap_or("viz").to_owned();
            self.control.push(osc::notify(&format!("{title} {what}")));
        }
    }

    // ----- Terminal reports ---------------------------------------------

    /// Status, title, and directory sequences that changed since the last
    /// frame.
    pub fn reports(&mut self) -> Vec<String> {
        let mut out = std::mem::take(&mut self.control);
        let status = self.program_status();
        if self.reported.as_ref() != Some(&status) {
            out.push(osc::program_status(&status));
            out.push(osc::progress(status.state));
            self.reported = Some(status);
        }
        out.extend(self.agent_reports());
        let title = self
            .title()
            .map_or_else(|| "viz".to_owned(), |title| format!("viz · {title}"));
        if self.reported_title.as_ref() != Some(&title) {
            out.push(osc::title(&title));
            self.reported_title = Some(title);
        }
        if self.ctx.same_host
            && let Some(cwd) = self.state.as_ref().map(|state| state.cwd.clone())
            && self.reported_cwd.as_ref() != Some(&cwd)
        {
            out.push(osc::working_directory(&self.ctx.hostname, &cwd));
            self.reported_cwd = Some(cwd);
        }
        out
    }

    fn program_status(&self) -> osc::Status {
        let title = self.title().map(str::to_owned);
        if let Some(request) = self.request() {
            let (kind, message) = match &request.body {
                RequestBody::Permission { title, .. } => (osc::Blocked::Permission, title.clone()),
                RequestBody::Question { message, .. } => (osc::Blocked::Question, message.clone()),
            };
            return osc::Status {
                state: osc::State::Blocked(kind),
                title,
                message: Some(message),
            };
        }
        if self.working() || self.launching {
            return osc::Status {
                state: osc::State::Working,
                title,
                message: self.transcript.running_tool().map(str::to_owned),
            };
        }
        osc::Status {
            state: self.unseen.unwrap_or(osc::State::Idle),
            title,
            message: None,
        }
    }

    /// Sequences for leaving: a thread still running keeps running on the
    /// server, but this terminal no longer follows it.
    pub fn farewell(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .reported_agents
            .keys()
            .map(|key| osc::clear_agent(key))
            .collect();
        let state = self.reported.as_ref().map(|status| status.state);
        match state {
            Some(osc::State::Working | osc::State::Blocked(_)) => {
                out.push(osc::program_status(&osc::Status {
                    state: osc::State::Idle,
                    title: self.title().map(str::to_owned),
                    message: None,
                }));
                out.push(osc::progress(osc::State::Idle));
            }
            _ => out.push(osc::progress(osc::State::Idle)),
        }
        out
    }

    // ----- Keys ---------------------------------------------------------

    pub fn paste(&mut self, text: &str) {
        if let Some(pick) = &mut self.pick {
            let query = format!("{}{}", pick.query(), text.replace(['\n', '\r'], " "));
            pick.set_query(query);
            return;
        }
        self.editor.paste(text);
        self.refresh_completion();
    }

    pub fn key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if self.unseen.is_some() {
            self.unseen = None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.interrupt_key();
            return;
        }
        self.quit_armed = None;
        if self.pick.is_some() {
            self.pick_key(key);
            return;
        }
        if self.answering.is_some() && self.request_key(key) {
            return;
        }
        self.editor_key(key);
    }

    /// Ctrl+C closes a picker, else clears the prompt (and its suggestions),
    /// else arms quitting.
    fn interrupt_key(&mut self) {
        if self.pick.take().is_some() {
            return;
        }
        if !self.editor.is_empty() {
            self.editor.clear();
            self.mentions.clear();
            self.completion = None;
            return;
        }
        if self.quit_armed.is_some_and(|at| at.elapsed() < QUIT_WINDOW) {
            self.effects.push(Effect::Quit);
        } else {
            self.quit_armed = Some(Instant::now());
            self.flash("Press ctrl+c again to quit");
        }
    }

    fn editor_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let width = usize::from(self.editor_width);
        if self.completion.is_some() && self.completion_key(key) {
            return;
        }
        match key.code {
            KeyCode::Enter if shift || (alt && !self.working()) => self.editor.insert("\n"),
            KeyCode::Char('j') if ctrl => self.editor.insert("\n"),
            KeyCode::Enter => self.submit(alt),
            KeyCode::Esc => {
                if self.working() {
                    self.stop();
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.editor.is_empty() {
                    self.effects.push(Effect::Quit);
                } else {
                    self.editor.delete();
                }
            }
            KeyCode::Char('g') if ctrl => {
                self.completion = None;
                self.effects
                    .push(Effect::Edit(self.editor.text().to_owned()));
                return;
            }
            KeyCode::BackTab => self.cycle_thinking(),
            KeyCode::Char('p') if ctrl => self.cycle_model(),
            KeyCode::Char('l') if ctrl => self.open_models(),
            KeyCode::Char('r') if ctrl => self.open_threads(),
            KeyCode::Char('t') if ctrl => {
                self.options.thinking = !self.options.thinking;
                self.flash(if self.options.thinking {
                    "Showing thinking"
                } else {
                    "Hiding thinking"
                });
            }
            KeyCode::Char('o') if ctrl => {
                self.options.tools = !self.options.tools;
                self.flash(if self.options.tools {
                    "Expanded tool output"
                } else {
                    "Collapsed tool output"
                });
            }
            KeyCode::Up if alt => self.dequeue(),
            KeyCode::Up => {
                if !self.editor.up(width) {
                    self.editor.history_previous();
                }
            }
            KeyCode::Down => {
                if !self.editor.down(width) {
                    self.editor.history_next();
                }
            }
            KeyCode::Left if ctrl || alt => self.editor.word_left(),
            KeyCode::Right if ctrl || alt => self.editor.word_right(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Char('b') if ctrl => self.editor.left(),
            KeyCode::Char('f') if ctrl => self.editor.right(),
            KeyCode::Char('b') if alt => self.editor.word_left(),
            KeyCode::Char('f') if alt => self.editor.word_right(),
            KeyCode::Home => self.editor.line_start(),
            KeyCode::End => self.editor.line_end(),
            KeyCode::Char('a') if ctrl => self.editor.line_start(),
            KeyCode::Char('e') if ctrl => self.editor.line_end(),
            KeyCode::Backspace if alt || ctrl => self.editor.delete_word_back(),
            KeyCode::Char('w' | 'h') if ctrl => {
                if key.code == KeyCode::Char('h') {
                    self.editor.backspace();
                } else {
                    self.editor.delete_word_back();
                }
            }
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete | KeyCode::Char('d') if alt => self.editor.delete_word_forward(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Char('u') if ctrl => self.editor.kill_to_line_start(),
            KeyCode::Char('k') if ctrl => self.editor.kill_to_line_end(),
            KeyCode::Tab => self.refresh_completion(),
            KeyCode::Char(ch) if !ctrl && !alt => {
                let mut buffer = [0; 4];
                self.editor.insert(ch.encode_utf8(&mut buffer));
            }
            _ => return,
        }
        self.refresh_completion();
    }

    /// Handles a key while suggestions are shown; `false` passes it on.
    fn completion_key(&mut self, key: KeyEvent) -> bool {
        let Some(completion) = &mut self.completion else {
            return false;
        };
        match key.code {
            KeyCode::Up => {
                completion.selected = completion
                    .selected
                    .checked_sub(1)
                    .unwrap_or_else(|| completion.items.len().saturating_sub(1));
            }
            KeyCode::Down => {
                completion.selected = (completion.selected + 1) % completion.items.len().max(1);
            }
            KeyCode::Esc => self.completion = None,
            KeyCode::Tab => self.accept_completion(false),
            KeyCode::Enter if key.modifiers.is_empty() => self.accept_completion(true),
            _ => return false,
        }
        true
    }

    fn accept_completion(&mut self, submit: bool) {
        let Some(completion) = self.completion.take() else {
            return;
        };
        let Some(item) = completion.items.get(completion.selected).cloned() else {
            return;
        };
        match completion.kind {
            CompletionKind::Command => {
                let takes_args = item.command.as_ref().is_some_and(Candidate::takes_args);
                if submit && !takes_args {
                    self.editor.set_text(format!("/{}", item.label));
                    self.submit(false);
                } else {
                    self.editor.set_text(format!("/{} ", item.label));
                }
            }
            CompletionKind::File { range } => {
                let path = item.label.trim_end_matches('/').to_owned();
                self.remember_mention(Mention {
                    sigil: '@',
                    text: path.clone(),
                    target: PromptRef::File {
                        path,
                        directory: item.directory,
                    },
                });
                self.editor.replace(range, &item.insert);
                if item.directory {
                    // Keep completing inside the directory.
                    self.editor.backspace();
                    self.refresh_completion();
                }
            }
            CompletionKind::Skill { range } => {
                self.remember_mention(Mention {
                    sigil: '$',
                    text: item.label.clone(),
                    target: PromptRef::Skill {
                        name: item.label.clone(),
                    },
                });
                self.editor.replace(range, &item.insert);
            }
        }
    }

    fn remember_mention(&mut self, mention: Mention) {
        if !self.mentions.contains(&mention) {
            self.mentions.push(mention);
        }
    }

    /// The commands and skills the current or next thread's harness offers.
    fn commands(&self) -> &[viz_client::protocol::SlashCommand] {
        self.state
            .as_ref()
            .map(|state| state.commands.as_slice())
            .or_else(|| self.harness().map(|harness| harness.commands.as_slice()))
            .unwrap_or_default()
    }

    fn refresh_completion(&mut self) {
        if let Some(query) = self.editor.command_query() {
            let items: Vec<Suggestion> = commands::complete(query, self.commands())
                .into_iter()
                .map(|candidate| Suggestion {
                    label: candidate.name.clone(),
                    detail: candidate.description.clone(),
                    insert: String::new(),
                    directory: false,
                    command: Some(candidate),
                })
                .collect();
            let selected = self
                .completion
                .as_ref()
                .filter(|completion| completion.kind == CompletionKind::Command)
                .map_or(0, |completion| {
                    completion.selected.min(items.len().saturating_sub(1))
                });
            self.completion = (!items.is_empty()).then_some(Completion {
                kind: CompletionKind::Command,
                items,
                selected,
            });
            return;
        }
        if let Some((range, query)) = self.editor.token('$') {
            let items: Vec<Suggestion> = commands::skills(query, self.commands())
                .into_iter()
                .map(|skill| Suggestion {
                    label: skill.name.clone(),
                    detail: skill.description.clone(),
                    insert: format!("${} ", skill.name),
                    directory: false,
                    command: None,
                })
                .collect();
            self.completion = (!items.is_empty()).then_some(Completion {
                kind: CompletionKind::Skill { range },
                items,
                selected: 0,
            });
            return;
        }
        if let Some((_, query)) = self.editor.token('@')
            && let Some(root) = self.file_root()
        {
            self.files_generation += 1;
            self.effects.push(Effect::Job(Job::Files {
                root,
                query: query.to_owned(),
                generation: self.files_generation,
            }));
            return;
        }
        self.completion = None;
    }

    fn file_root(&self) -> Option<FileRoot> {
        if let Some(thread) = self.thread {
            return Some(FileRoot::Thread { thread });
        }
        (!self.settings.register)
            .then(|| self.settings.project.clone())
            .flatten()
            .map(|project| FileRoot::Project { project })
    }

    // ----- Submitting ---------------------------------------------------

    /// Replaces the prompt with text returned from the external editor.
    pub fn edited(&mut self, text: String) {
        self.editor.set_text(text);
        self.refresh_completion();
    }

    /// Submits `text` as if typed, such as a prompt given on the command line.
    pub fn submit_text(&mut self, text: &str) {
        self.editor.set_text(text);
        self.submit(false);
    }

    fn submit(&mut self, steer: bool) {
        if self.editor.text().trim().is_empty() {
            return;
        }
        if let Some((command, args)) = commands::parse(self.editor.text().trim()) {
            let args = args.to_owned();
            let text = self.editor.submit();
            self.effects.push(Effect::Remember(text));
            self.completion = None;
            self.run(command, &args);
            return;
        }
        if self.launching {
            self.flash("Starting the thread…");
            return;
        }
        let text = self.editor.submit();
        self.effects.push(Effect::Remember(text.clone()));
        self.completion = None;
        let prompt = self.prompt(&text);
        if let Some(thread) = self.thread {
            let mode = self.working().then_some(if steer {
                SendMode::Steer
            } else {
                SendMode::Queue
            });
            if mode.is_none() {
                self.pending_prompt = Some(text);
            }
            self.effects.push(Effect::Job(Job::Send {
                thread,
                prompt,
                mode,
            }));
        } else {
            self.launch(prompt, text);
        }
    }

    /// Builds a prompt, turning completed `@file` and `$skill` mentions into
    /// references. A mention matches only where it is followed by whitespace,
    /// the end, or (for a directory) a slash; the longest match wins.
    fn prompt(&mut self, text: &str) -> Prompt {
        let mentions = std::mem::take(&mut self.mentions);
        let mut prompt = Prompt::new(String::new());
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find(['@', '$']) {
            let sigil = rest[at..].chars().next().unwrap_or('@');
            let after = &rest[at + 1..];
            out.push_str(&rest[..at]);
            let found = mentions
                .iter()
                .filter(|mention| {
                    mention.sigil == sigil
                        && after.starts_with(mention.text.as_str())
                        && after[mention.text.len()..]
                            .chars()
                            .next()
                            .is_none_or(|ch| ch.is_whitespace() || (sigil == '@' && ch == '/'))
                })
                .max_by_key(|mention| mention.text.len());
            if let Some(mention) = found {
                let label = if sigil == '$' {
                    format!("${}", mention.text)
                } else {
                    mention.text.clone()
                };
                out.push_str(&prompt.reference(&label, mention.target.clone()));
                let slash = sigil == '@' && after[mention.text.len()..].starts_with('/');
                rest = &after[mention.text.len() + usize::from(slash)..];
            } else {
                out.push(sigil);
                rest = after;
            }
        }
        out.push_str(rest);
        prompt.text = out;
        prompt
    }

    fn launch(&mut self, prompt: Prompt, text: String) {
        let launch = LaunchThread {
            title: self.settings.title.clone(),
            prompt: Some(prompt),
            request_id: None,
            placement: Placement {
                project: self.settings.project.clone(),
                worktree: self.settings.worktree.clone(),
                harness: self.settings.harness.clone(),
                model: self.settings.model.clone(),
                thinking: self.settings.thinking.clone(),
            },
            access: self.settings.access.clone(),
            options: self.settings.options.clone(),
        };
        let register = self
            .settings
            .register
            .then(|| self.settings.project.clone())
            .flatten();
        self.launching = true;
        self.pending_prompt = Some(text);
        self.effects.push(Effect::Job(Job::Launch {
            launch: Box::new(launch),
            register,
        }));
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread {
            self.effects.push(Effect::Job(Job::Stop(thread)));
            self.flash("Interrupting…");
        }
    }

    fn dequeue(&mut self) {
        let (Some(thread), Some(queued)) = (
            self.thread,
            self.state.as_ref().and_then(|state| state.queue.last()),
        ) else {
            return;
        };
        let text = queued.prompt.display_text();
        let run = queued.run;
        if !self.editor.is_empty() {
            self.editor.insert("\n");
        }
        self.editor.insert(&text);
        self.effects.push(Effect::Job(Job::Dequeue { thread, run }));
    }

    /// Leaves the current thread for `thread`, marking the switch in
    /// scrollback with `title`, or the thread's own title when known.
    fn switch_to(&mut self, thread: ThreadId, title: Option<String>) {
        if self.thread == Some(thread) {
            return;
        }
        self.thread = Some(thread);
        self.state = None;
        self.answering = None;
        self.unseen = None;
        self.run_started = None;
        self.cost = None;
        self.last_answer = None;
        self.pending_prompt = None;
        self.git = None;
        self.transcript.reset();
        self.outbox.clear();
        let title = title
            .or_else(|| self.summary().map(|summary| summary.title.clone()))
            .unwrap_or_else(|| thread.short());
        self.history.push(History::Lines(vec![
            Line::default(),
            Line::styled(format!("── {title} ──"), theme::dim()),
        ]));
        self.effects.push(Effect::Watch(thread));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::new(
            Context {
                same_host: true,
                hostname: "box".into(),
                environment: "test".into(),
                cwd: "/tmp".into(),
            },
            Settings::default(),
        )
    }

    #[test]
    fn mentions_become_file_references() {
        let mut app = app();
        app.mentions.push(Mention {
            sigil: '@',
            text: "src/main.rs".into(),
            target: PromptRef::File {
                path: "src/main.rs".into(),
                directory: false,
            },
        });
        let prompt = app.prompt("fix @src/main.rs and @other");
        assert_eq!(prompt.text, "fix [src\\/main\\.rs](ref:0) and @other");
        assert_eq!(
            prompt.refs,
            [PromptRef::File {
                path: "src/main.rs".into(),
                directory: false
            }]
        );
    }

    #[test]
    fn skills_become_skill_references() {
        let mut app = app();
        app.mentions.push(Mention {
            sigil: '$',
            text: "review".into(),
            target: PromptRef::Skill {
                name: "review".into(),
            },
        });
        let prompt = app.prompt("$review this, costs $5");
        assert_eq!(prompt.text, "[\\$review](ref:0) this, costs $5");
        assert_eq!(
            prompt.refs,
            [PromptRef::Skill {
                name: "review".into()
            }]
        );
    }

    #[test]
    fn first_prompt_launches_with_the_settings() {
        let mut app = app();
        app.settings.project = Some("/tmp/project".into());
        app.settings.register = true;
        app.editor.insert("hello");
        app.submit(false);
        let effects = app.take_effects();
        let Some(Effect::Job(Job::Launch { launch, register })) = effects.last() else {
            panic!("expected a launch, got {effects:?}");
        };
        assert_eq!(register.as_deref(), Some("/tmp/project"));
        assert_eq!(launch.placement.project.as_deref(), Some("/tmp/project"));
        assert_eq!(app.pending_prompt.as_deref(), Some("hello"));
    }

    #[test]
    fn ctrl_c_clears_the_prompt_while_suggesting() {
        let mut app = app();
        app.take_effects();
        app.editor.insert("/di");
        app.refresh_completion();
        assert!(app.completion.is_some());
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.editor.is_empty());
        assert!(app.completion.is_none());
    }

    fn history_text(app: &App) -> String {
        app.history
            .iter()
            .filter_map(|item| match item {
                History::Lines(lines) => Some(lines),
                History::Raw(_) => None,
            })
            .flatten()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn finished_tool(key: &str, output: &str) -> TranscriptEntry {
        let mut tool = viz_client::protocol::ToolCall::new(key.to_owned());
        tool.title = "build".to_owned();
        tool.status = viz_client::protocol::ToolCallStatus::Completed;
        tool.display_output = Some(output.to_owned());
        TranscriptEntry {
            key: key.to_owned(),
            order: 0,
            body: Body::Tool(Box::new(tool)),
        }
    }

    #[test]
    fn trimmed_entries_wait_for_their_full_content() {
        let mut app = app();
        app.thread = Some(ThreadId::from_u128(1));
        app.take_effects();
        let trimmed = EntryId::from_u128(1);
        app.transcript.append([
            Entry {
                id: trimmed,
                full: Some(2_000),
                data: EntryData::Transcript(finished_tool("t:0", "first lines")),
            },
            Entry {
                id: EntryId::from_u128(2),
                full: None,
                data: EntryData::Continued,
            },
        ]);
        app.write_ready();
        assert!(
            app.history.is_empty(),
            "later entries wait behind the fetch"
        );
        assert!(app.take_effects().iter().any(|effect| matches!(
            effect,
            Effect::Job(Job::Hydrate { entry, payload, .. }) if *entry == trimmed && *payload == trimmed
        )));

        let full = EntryData::Transcript(finished_tool("t:0", "first lines\nthe real ending"));
        app.hydrated(trimmed, Ok(Box::new(full)));
        let text = history_text(&app);
        assert!(text.contains("the real ending"));
        assert!(!text.contains("shortened by the server"));
        assert!(text.contains("continued"), "the held entry follows");
        assert!(app.outbox.is_empty());
    }

    #[test]
    fn hydrated_tool_output_over_preview_cap_shows_real_ending() {
        let mut app = app();
        app.thread = Some(ThreadId::from_u128(1));
        let trimmed = EntryId::from_u128(1);
        app.transcript.append([Entry {
            id: trimmed,
            full: Some(20_000),
            data: EntryData::Transcript(finished_tool("t:0", "prefix")),
        }]);
        app.write_ready();

        let big = format!("{}\nfinal marker line", "x".repeat(12_000));
        app.hydrated(
            trimmed,
            Ok(Box::new(EntryData::Transcript(finished_tool("t:0", &big)))),
        );
        let text = history_text(&app);
        assert!(
            text.contains("final marker line"),
            "expected the real ending past 8k chars, got: {text}"
        );
    }

    #[test]
    fn a_failed_fetch_writes_the_trimmed_entry() {
        let mut app = app();
        app.thread = Some(ThreadId::from_u128(1));
        let trimmed = EntryId::from_u128(1);
        app.transcript.append([Entry {
            id: trimmed,
            full: Some(2_000),
            data: EntryData::Transcript(finished_tool("t:0", "first lines")),
        }]);
        app.write_ready();
        app.hydrated(trimmed, Err("gone".to_owned()));
        let text = history_text(&app);
        assert!(text.contains("first lines"));
        assert!(text.contains("shortened by the server; the full entry is 2 KB"));
    }

    #[test]
    fn double_ctrl_c_quits() {
        let mut app = app();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.take_effects();
        app.key(ctrl_c);
        assert!(app.take_effects().is_empty());
        app.key(ctrl_c);
        assert!(matches!(app.take_effects().as_slice(), [Effect::Quit]));
    }
}
