//! The TUI's state and its response to input and server changes.
//!
//! The app never performs I/O. It records [`Effect`]s, which the run loop
//! executes against the client and answers with [`Outcome`]s, and it queues
//! scrollback output for the next frame.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use viz_client::{
    core::Change,
    protocol::{
        AccessMode, AnswerRequest, ConfigOption, ConfigureThread, Entry, EntryData, FieldKind,
        FileRoot, FileSearchKind, FileSearchMatch, ForkPoint, ForkThread, Forked, FormValue,
        Harness, HarnessRequestId, LaunchThread, Launched, OptionChoice, OptionValue, Patch,
        Placement, Prompt, PromptRef, RequestAnswer, RequestBody, RequestState, RunRequest,
        SendMode, SetThreadAccess, ThreadChange, ThreadId, ThreadState, ThreadStatus,
        ThreadSummary, UpdateThread, UsageCost, WorkspaceSnapshot, question_fields,
    },
};

use super::{
    commands::{self, Builtin, Candidate},
    editor::Editor,
    osc,
    picker::{Item, Picker},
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
pub(super) const FILE_LIMIT: u16 = 12;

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
}

/// Work for the run loop.
#[derive(Debug)]
pub enum Effect {
    Watch(ThreadId),
    Unwatch,
    Job(Job),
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
    /// A value of the option in a category.
    Option {
        category: &'static str,
        value: String,
    },
    Access(AccessMode),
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
    /// Completed `@` mentions: the path and whether it is a directory.
    mentions: Vec<(String, bool)>,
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
        self.working() || self.launching || self.offline.is_some()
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
            self.switch_to(thread);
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
                self.effects.push(Effect::Watch(launched.thread));
            }
            Outcome::Forked(forked) => {
                self.say(Line::styled("Forked into a new thread", theme::dim()));
                self.switch_to(forked.thread);
                if let Some(prompt) = forked.prompt {
                    self.editor.set_text(prompt.display_text());
                }
            }
            Outcome::Harnesses(harnesses) => self.harnesses = harnesses,
            Outcome::Files { generation, files } => {
                if generation == self.files_generation
                    && let Some((range, _)) = self.editor.mention_query()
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

    /// Writes the entries that are final to scrollback.
    fn write_ready(&mut self) {
        for entry in self.transcript.drain_ready() {
            self.write_entry(&entry);
        }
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
        let state = self.reported.as_ref().map(|status| status.state);
        match state {
            Some(osc::State::Working | osc::State::Blocked(_)) => vec![
                osc::program_status(&osc::Status {
                    state: osc::State::Idle,
                    title: self.title().map(str::to_owned),
                    message: None,
                }),
                osc::progress(osc::State::Idle),
            ],
            _ => vec![osc::progress(osc::State::Idle)],
        }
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

    fn interrupt_key(&mut self) {
        if self.pick.take().is_some() || self.completion.take().is_some() {
            return;
        }
        if !self.editor.is_empty() {
            self.editor.clear();
            self.mentions.clear();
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
                let candidate = item.command.as_ref();
                let takes_args = candidate.is_some_and(|candidate| {
                    candidate.harness && candidate.hint.is_some() || candidate.name == "name"
                });
                if submit && !takes_args {
                    self.editor.set_text(format!("/{}", item.label));
                    self.submit(false);
                } else {
                    self.editor.set_text(format!("/{} ", item.label));
                }
            }
            CompletionKind::File { range } => {
                let path = item.label.trim_end_matches('/').to_owned();
                if !self.mentions.iter().any(|(known, _)| *known == path) {
                    self.mentions.push((path, item.directory));
                }
                self.editor.replace(range, &item.insert);
                if item.directory {
                    // Keep completing inside the directory.
                    self.editor.backspace();
                    self.refresh_completion();
                }
            }
        }
    }

    fn refresh_completion(&mut self) {
        if let Some(query) = self.editor.command_query() {
            let commands = self
                .state
                .as_ref()
                .map(|state| state.commands.as_slice())
                .or_else(|| self.harness().map(|harness| harness.commands.as_slice()))
                .unwrap_or_default();
            let items: Vec<Suggestion> = commands::complete(query, commands)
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
        if let Some((_, query)) = self.editor.mention_query()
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
            self.editor.submit();
            self.completion = None;
            self.run(command, &args);
            return;
        }
        if self.launching {
            self.flash("Starting the thread…");
            return;
        }
        let text = self.editor.submit();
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

    /// Builds a prompt, turning completed `@` mentions into file references.
    fn prompt(&mut self, text: &str) -> Prompt {
        let mut prompt = Prompt::new(String::new());
        let mut rest = text;
        let mut out = String::new();
        let mentions = std::mem::take(&mut self.mentions);
        while let Some(at) = rest.find('@') {
            let after = &rest[at + 1..];
            let found = mentions
                .iter()
                .filter(|(path, _)| {
                    after.starts_with(path.as_str())
                        && after[path.len()..]
                            .chars()
                            .next()
                            .is_none_or(|ch| ch.is_whitespace() || ch == '/')
                })
                .max_by_key(|(path, _)| path.len());
            out.push_str(&rest[..at]);
            if let Some((path, directory)) = found {
                let length = path.len() + usize::from(after[path.len()..].starts_with('/'));
                out.push_str(&prompt.reference(
                    path,
                    PromptRef::File {
                        path: path.clone(),
                        directory: *directory,
                    },
                ));
                rest = &after[length..];
            } else {
                out.push('@');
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
                worktree: None,
                harness: self.settings.harness.clone(),
                model: self.settings.model.clone(),
                thinking: self.settings.thinking.clone(),
            },
            access: self.settings.access.clone(),
            options: BTreeMap::new(),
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

    fn switch_to(&mut self, thread: ThreadId) {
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
        self.transcript.reset();
        let title = self
            .summary()
            .map_or_else(|| thread.short(), |summary| summary.title.clone());
        self.history.push(History::Lines(vec![
            Line::default(),
            Line::styled(format!("── {title} ──"), theme::dim()),
        ]));
        self.effects.push(Effect::Watch(thread));
    }

    // ----- Commands -----------------------------------------------------

    fn run(&mut self, command: Builtin, args: &str) {
        match command {
            Builtin::New => {
                if self.thread.take().is_some() {
                    self.effects.push(Effect::Unwatch);
                }
                self.state = None;
                self.answering = None;
                self.unseen = None;
                self.cost = None;
                self.last_answer = None;
                self.settings.title = None;
                self.transcript.reset();
                self.history.push(History::Lines(vec![
                    Line::default(),
                    Line::styled("── new thread ──", theme::dim()),
                ]));
            }
            Builtin::Resume => self.open_threads(),
            Builtin::Model => self.open_models(),
            Builtin::Thinking => self.open_thinking(),
            Builtin::Access => self.open_access(),
            Builtin::Name => self.rename(args),
            Builtin::Session => self.describe(),
            Builtin::Fork => match self.thread {
                Some(thread) => self.effects.push(Effect::Job(Job::Fork(ForkThread {
                    thread,
                    point: ForkPoint::Head,
                    worktree: None,
                    harness: None,
                    title: None,
                    request_id: None,
                }))),
                None => self.flash("Nothing to fork yet"),
            },
            Builtin::Copy => match self.last_answer.clone() {
                Some(answer) => {
                    self.control.push(osc::clipboard(&answer));
                    self.flash("Copied the last answer");
                }
                None => self.flash("Nothing to copy yet"),
            },
            Builtin::Stop => self.stop(),
            Builtin::Hotkeys => {
                let mut lines = vec![
                    Line::default(),
                    Line::styled("Keyboard shortcuts", theme::bold()),
                ];
                lines.extend(commands::HOTKEYS.iter().map(|(keys, action)| {
                    Line::from(vec![
                        ratatui::text::Span::styled(format!("  {keys:<24}"), theme::accent()),
                        ratatui::text::Span::styled((*action).to_owned(), theme::dim()),
                    ])
                }));
                self.history.push(History::Lines(lines));
            }
            Builtin::Quit => self.effects.push(Effect::Quit),
        }
    }

    fn rename(&mut self, title: &str) {
        if title.is_empty() {
            self.flash("Usage: /name <title>");
            return;
        }
        match self.thread {
            Some(thread) => self.effects.push(Effect::Job(Job::Retitle(UpdateThread {
                thread,
                title: Some(title.to_owned()),
                project: Patch::Keep,
            }))),
            None => self.settings.title = Some(title.to_owned()),
        }
        self.flash(format!("Renamed to “{title}”"));
    }

    fn describe(&mut self) {
        let mut rows: Vec<(&str, String)> = vec![("environment", self.ctx.environment.clone())];
        if let Some(thread) = self.thread {
            rows.push(("thread", thread.to_string()));
        }
        if let Some(title) = self.title() {
            rows.push(("title", title.to_owned()));
        }
        if let Some(state) = &self.state {
            rows.push(("harness", state.harness.clone()));
            rows.push(("directory", state.cwd.clone()));
            if let Some(worktree) = &state.worktree {
                rows.push((
                    "worktree",
                    worktree
                        .branch
                        .clone()
                        .unwrap_or_else(|| worktree.path.clone()),
                ));
            }
            rows.push(("access", state.access.current.label.clone()));
            if let Some(usage) = state.usage {
                rows.push((
                    "context",
                    format!(
                        "{} of {}",
                        render::tokens(usage.used),
                        render::tokens(usage.size)
                    ),
                ));
            }
        } else if let Some(project) = &self.settings.project {
            rows.push(("project", project.clone()));
        }
        if let Some(model) = self.current_value("model") {
            rows.push(("model", model));
        }
        if let Some(cost) = &self.cost {
            rows.push(("cost", format!("{} {}", cost.amount, cost.currency)));
        }
        let mut lines = vec![Line::default()];
        lines.extend(rows.into_iter().map(|(label, value)| {
            Line::from(vec![
                ratatui::text::Span::styled(format!("{label:<12}"), theme::dim()),
                ratatui::text::Span::raw(value),
            ])
        }));
        self.history.push(History::Lines(lines));
    }

    // ----- Options ------------------------------------------------------

    /// The live option of a category, or the catalog's for a new thread.
    pub fn option(&self, category: &str) -> Option<ConfigOption> {
        if let Some(state) = &self.state {
            return state
                .options
                .iter()
                .find(|option| option.category.as_deref() == Some(category))
                .cloned();
        }
        let harness = self.harness()?;
        if category == "thought_level"
            && let Some(dependent) = self.model_choice().and_then(|choice| choice.thinking)
        {
            return Some(ConfigOption {
                id: dependent.id,
                name: dependent.name,
                description: dependent.description,
                category: Some(category.to_owned()),
                kind: viz_client::protocol::OptionKind::Select,
                value: self
                    .settings
                    .thinking
                    .clone()
                    .map_or(dependent.value, OptionValue::Select),
                choices: dependent
                    .choices
                    .into_iter()
                    .map(|choice| OptionChoice {
                        value: choice.value,
                        name: choice.name,
                        description: choice.description,
                        group: None,
                        thinking: None,
                    })
                    .collect(),
            });
        }
        let mut option = harness
            .options
            .iter()
            .find(|option| option.category.as_deref() == Some(category))
            .cloned()?;
        let chosen = match category {
            "model" => self.settings.model.clone(),
            "thought_level" => self.settings.thinking.clone(),
            _ => None,
        };
        if let Some(chosen) = chosen {
            option.value = OptionValue::Select(chosen);
        }
        Some(option)
    }

    fn model_choice(&self) -> Option<OptionChoice> {
        let harness = self.harness()?;
        let option = harness
            .options
            .iter()
            .find(|option| option.category.as_deref() == Some("model"))?;
        let value = self
            .settings
            .model
            .clone()
            .or_else(|| match &option.value {
                OptionValue::Select(value) => Some(value.clone()),
                OptionValue::Boolean(_) => None,
            })?;
        option
            .choices
            .iter()
            .find(|choice| choice.value == value)
            .cloned()
    }

    /// The display name of an option's current value.
    pub fn current_value(&self, category: &str) -> Option<String> {
        let option = self.option(category)?;
        let OptionValue::Select(value) = &option.value else {
            return None;
        };
        Some(
            option
                .choices
                .iter()
                .find(|choice| choice.value == *value)
                .map_or_else(|| value.clone(), |choice| choice.name.clone()),
        )
    }

    fn set_option(&mut self, category: &str, value: String) {
        if let (Some(thread), Some(option)) = (self.thread, self.option(category)) {
            self.effects
                .push(Effect::Job(Job::Configure(ConfigureThread {
                    thread,
                    option: option.id,
                    value: OptionValue::Select(value),
                })));
            return;
        }
        match category {
            "model" => {
                self.settings.model = Some(value);
                self.settings.thinking = None;
            }
            "thought_level" => self.settings.thinking = Some(value),
            _ => {}
        }
    }

    fn cycle(&mut self, category: &str, label: &str) {
        let Some(option) = self
            .option(category)
            .filter(|option| !option.choices.is_empty())
        else {
            self.flash(format!("This harness has no {label} to choose"));
            return;
        };
        let current = match &option.value {
            OptionValue::Select(value) => option
                .choices
                .iter()
                .position(|choice| choice.value == *value),
            OptionValue::Boolean(_) => None,
        };
        let next = current.map_or(0, |index| (index + 1) % option.choices.len());
        let choice = option.choices[next].clone();
        self.flash(format!("{}: {}", option.name, choice.name));
        self.set_option(category, choice.value);
    }

    fn cycle_thinking(&mut self) {
        self.cycle("thought_level", "thinking levels");
    }

    fn cycle_model(&mut self) {
        self.cycle("model", "models");
    }

    fn option_picker(&self, category: &'static str, title: &str) -> Option<Pick> {
        let option = self
            .option(category)
            .filter(|option| !option.choices.is_empty())?;
        let current = match &option.value {
            OptionValue::Select(value) => Some(value.clone()),
            OptionValue::Boolean(_) => None,
        };
        let items = option
            .choices
            .into_iter()
            .map(|choice| Item {
                current: current.as_deref() == Some(choice.value.as_str()),
                detail: [choice.group, choice.description]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · "),
                label: choice.name,
                value: Choice::Option {
                    category,
                    value: choice.value,
                },
            })
            .collect();
        Some(Picker::new(title, items))
    }

    fn open_models(&mut self) {
        match self.option_picker("model", "Model") {
            Some(picker) => self.pick = Some(picker),
            None => self.flash("This harness has no models to choose"),
        }
    }

    fn open_thinking(&mut self) {
        match self.option_picker("thought_level", "Thinking") {
            Some(picker) => self.pick = Some(picker),
            None => self.flash("This model has no thinking levels"),
        }
    }

    fn open_access(&mut self) {
        let (current, modes) = match &self.state {
            Some(state) => (
                Some(state.access.current.clone()),
                state.access.modes.clone(),
            ),
            None => (
                self.settings.access.clone(),
                self.harness()
                    .map(|harness| harness.access.clone())
                    .unwrap_or_default(),
            ),
        };
        if modes.is_empty() {
            self.flash("This harness has no access modes");
            return;
        }
        let items = modes
            .into_iter()
            .map(|mode| Item {
                current: current.as_ref() == Some(&mode),
                label: mode.label.clone(),
                detail: access_detail(mode.kind).to_owned(),
                value: Choice::Access(mode),
            })
            .collect();
        self.pick = Some(Picker::new("Access", items));
    }

    fn open_threads(&mut self) {
        let Some(workspace) = &self.workspace else {
            self.flash("Loading threads…");
            return;
        };
        let mut threads: Vec<&ThreadSummary> = workspace
            .threads
            .iter()
            .filter(|thread| !thread.lifecycle.archived && thread.parent.is_none())
            .collect();
        // Threads in this directory's project first, then the most recent.
        let project = self.settings.project.as_deref();
        threads.sort_by(|a, b| {
            let here =
                |thread: &ThreadSummary| thread.project.as_deref() == project && project.is_some();
            here(b).cmp(&here(a)).then(b.updated_at.cmp(&a.updated_at))
        });
        let now = jiff::Timestamp::now().as_millisecond();
        let projects = &workspace.projects;
        let items = threads
            .into_iter()
            .map(|thread| {
                let project = thread.project.as_deref().map(|path| {
                    projects
                        .iter()
                        .find(|project| project.path == path)
                        .map_or(path, |project| project.name.as_str())
                });
                let status = match thread.status {
                    ThreadStatus::Working => Some("working"),
                    ThreadStatus::Failed => Some("failed"),
                    ThreadStatus::Idle => thread.attention.map(|attention| match attention {
                        viz_client::protocol::Attention::Approval => "needs approval",
                        viz_client::protocol::Attention::Question => "has a question",
                        viz_client::protocol::Attention::Failure => "failed",
                        viz_client::protocol::Attention::Unread => "unread",
                    }),
                };
                let detail = [
                    project.map(str::to_owned),
                    Some(thread.harness_name.clone()),
                    Some(ago(now - thread.updated_at)),
                    status.map(str::to_owned),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                Item {
                    label: thread.title.clone(),
                    detail,
                    current: Some(thread.id) == self.thread,
                    value: Choice::Thread(thread.id),
                }
            })
            .collect();
        self.pick = Some(Picker::new(THREADS, items));
    }

    fn pick_key(&mut self, key: KeyEvent) {
        let Some(pick) = &mut self.pick else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.pick = None;
            }
            KeyCode::Enter => {
                if let Some(pick) = self.pick.take() {
                    self.chose(pick);
                }
            }
            KeyCode::Up => pick.up(),
            KeyCode::Char('p') if ctrl => pick.up(),
            KeyCode::Down => pick.down(),
            KeyCode::Char('n') if ctrl => pick.down(),
            KeyCode::PageUp => pick.page_up(),
            KeyCode::PageDown => pick.page_down(),
            KeyCode::Backspace => pick.pop(),
            KeyCode::Char(ch) if !ctrl => pick.push(ch),
            _ => {}
        }
    }

    fn chose(&mut self, pick: Pick) {
        match pick.into_selected() {
            Some(Choice::Thread(thread)) => self.switch_to(thread),
            Some(Choice::Option { category, value }) => self.set_option(category, value),
            Some(Choice::Access(mode)) => match self.thread {
                Some(thread) => self.effects.push(Effect::Job(Job::Access(SetThreadAccess {
                    thread,
                    access: Some(mode),
                }))),
                None => self.settings.access = Some(mode),
            },
            None => {}
        }
    }

    // ----- Requests -----------------------------------------------------

    /// Handles a key while a request waits; `false` passes it to the editor
    /// for typing a free-text answer.
    fn request_key(&mut self, key: KeyEvent) -> bool {
        let (Some(request), Some(thread)) = (self.request().cloned(), self.thread) else {
            self.answering = None;
            return false;
        };
        let Some(answering) = &mut self.answering else {
            return false;
        };
        let choices = request_choices(&request, answering.field);
        let typing = choices.is_none();
        match key.code {
            KeyCode::Esc => {
                match request.body {
                    RequestBody::Question { .. } => {
                        self.answer(thread, &request, RequestAnswer::Decline);
                    }
                    RequestBody::Permission { .. } => self.stop(),
                }
                return true;
            }
            _ if typing => {
                if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    let text = self.editor.submit();
                    self.answer_field(thread, &request, Some(text), None);
                    return true;
                }
                return false;
            }
            _ => {}
        }
        let count = choices.as_ref().map_or(0, Choices::len);
        let multiple = choices.as_ref().is_some_and(|choices| choices.multiple);
        match key.code {
            KeyCode::Up => answering.selected = answering.selected.saturating_sub(1),
            KeyCode::Down => {
                answering.selected = (answering.selected + 1).min(count.saturating_sub(1));
            }
            KeyCode::Char(' ') if multiple => {
                if let Some(value) = choices
                    .as_ref()
                    .and_then(|choices| choices.values.get(answering.selected))
                {
                    if let Some(at) = answering.chosen.iter().position(|chosen| chosen == value) {
                        answering.chosen.remove(at);
                    } else {
                        answering.chosen.push(value.clone());
                    }
                }
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = usize::from(digit as u8 - b'1');
                if index < count {
                    answering.selected = index;
                    self.choose(thread, &request);
                }
            }
            KeyCode::Enter => self.choose(thread, &request),
            _ => {}
        }
        true
    }

    fn choose(&mut self, thread: ThreadId, request: &RunRequest) {
        let Some(answering) = &self.answering else {
            return;
        };
        match &request.body {
            RequestBody::Permission { options, .. } => {
                if let Some(option) = options.get(answering.selected) {
                    let answer = RequestAnswer::Permission {
                        option: option.id.clone(),
                    };
                    self.answer(thread, request, answer);
                }
            }
            RequestBody::Question { .. } => {
                let Some(choices) = request_choices(request, answering.field) else {
                    return;
                };
                if choices.multiple {
                    let chosen = answering.chosen.clone();
                    self.answer_field(thread, request, None, Some(FormValue::Choices(chosen)));
                } else if let Some(value) = choices.values.get(answering.selected).cloned() {
                    let value = if choices.boolean {
                        FormValue::Boolean(value == "true")
                    } else {
                        FormValue::Text(value)
                    };
                    self.answer_field(thread, request, None, Some(value));
                }
            }
        }
    }

    /// Records one question field and sends the answer after the last.
    fn answer_field(
        &mut self,
        thread: ThreadId,
        request: &RunRequest,
        text: Option<String>,
        value: Option<FormValue>,
    ) {
        let RequestBody::Question { schema, .. } = &request.body else {
            return;
        };
        let fields: Vec<_> = question_fields(schema)
            .into_iter()
            .filter(|field| field.kind != FieldKind::Unsupported)
            .collect();
        let Some(answering) = &mut self.answering else {
            return;
        };
        let Some(field) = fields.get(answering.field) else {
            return;
        };
        let value = match (value, text) {
            (Some(value), _) => Ok(value),
            (None, Some(text)) if text.trim().is_empty() && !field.required => {
                answering.field += 1;
                Err(None)
            }
            (None, Some(text)) => field
                .parse_text(text)
                .map_err(|error| Some(error.to_string())),
            (None, None) => Err(None),
        };
        match value {
            Ok(value) if field.accepts(&value) => {
                answering.values.insert(field.name.to_owned(), value);
                answering.field += 1;
                answering.error = None;
            }
            Ok(_) => answering.error = Some("That answer isn’t allowed".to_owned()),
            Err(error) => answering.error = error,
        }
        answering.selected = 0;
        answering.chosen.clear();
        if answering.field >= fields.len() {
            let fields = std::mem::take(&mut answering.values);
            self.answer(thread, request, RequestAnswer::Accept { fields });
        }
    }

    fn answer(&mut self, thread: ThreadId, request: &RunRequest, answer: RequestAnswer) {
        self.effects.push(Effect::Job(Job::Answer(AnswerRequest {
            thread,
            request: request.id,
            answer,
        })));
        self.answering = None;
    }
}

/// The choices of a permission or a question field, or `None` for a field
/// answered by typing.
#[derive(Debug)]
pub struct Choices {
    pub labels: Vec<String>,
    pub values: Vec<String>,
    pub multiple: bool,
    pub boolean: bool,
}

impl Choices {
    pub const fn len(&self) -> usize {
        self.labels.len()
    }
}

pub fn request_choices(request: &RunRequest, field: usize) -> Option<Choices> {
    match &request.body {
        RequestBody::Permission { options, .. } => Some(Choices {
            labels: options.iter().map(|option| option.label.clone()).collect(),
            values: options.iter().map(|option| option.id.clone()).collect(),
            multiple: false,
            boolean: false,
        }),
        RequestBody::Question { schema, .. } => {
            let fields: Vec<_> = question_fields(schema)
                .into_iter()
                .filter(|field| field.kind != FieldKind::Unsupported)
                .collect();
            let field = fields.get(field)?;
            (!field.options.is_empty()).then(|| Choices {
                labels: field
                    .options
                    .iter()
                    .map(|option| option.label.to_owned())
                    .collect(),
                values: field
                    .options
                    .iter()
                    .map(|option| option.value.to_owned())
                    .collect(),
                multiple: field.kind == FieldKind::Choices,
                boolean: field.kind == FieldKind::Boolean,
            })
        }
    }
}

const fn access_detail(kind: viz_client::protocol::AccessKind) -> &'static str {
    use viz_client::protocol::AccessKind;
    match kind {
        AccessKind::Full => "Approve everything",
        AccessKind::Auto => "The harness decides; asks about the rest",
        AccessKind::AcceptEdits => "Approve edits; ask for the rest",
        AccessKind::Ask => "Ask before acting",
        AccessKind::ReadOnly => "Read and plan only",
    }
}

/// A duration in milliseconds as `5m`, `3h`, or `2d` ago.
fn ago(millis: i64) -> String {
    let seconds = millis / 1000;
    match seconds {
        ..60 => "just now".to_owned(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86_400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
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
        app.mentions.push(("src/main.rs".into(), false));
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
