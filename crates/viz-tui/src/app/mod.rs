use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use tokio::sync::mpsc;
use viz_client::{
    Change, Client, ConnectedThread, Error, LiveConnection, SessionEvent, SessionHandle,
    Submission, SubmissionOutcome, WatchId, content,
    draft::{DraftAttachment, DraftData, encode},
    fingerprint, placement,
    protocol::{
        EntryAnchor, EntryData, EntryId, EntryPage, Environment, FileRoot, FileSearchMatch,
        FormValue, GitBranch, GitDiff, GitStatus, Harness, HarnessRequestId, IdempotencyKey,
        ImportSession, Launched, ListBranches, ListEntries, ListEnvironments, ListHarnessSessions,
        ListHarnesses, ListWorktrees, Method, OptionValue, PromptAttachment, PromptRef,
        QueuedInput, RemoveQueuedInput, RemoveWorktree, RequestBody, RequestBodyView, RequestState,
        RunId, RunRequest, SearchFiles, SearchHit, SearchThreads, SendInput, StopScope, StopThread,
        ThreadChange, ThreadId, ThreadState, ThreadStatus, ThreadSummary, UsageCost,
        WorkspaceChange, Worktree, WorktreeTarget, limits,
    },
    submission_id,
    workspace::WorkspaceReplica,
};
use viz_transcript::present;

pub mod agents;
pub mod command;
pub mod draft;
pub mod options;
pub mod queue;
pub mod requests;

use options::{ImportBrowser, ResumeView};

pub use self::{
    agents::{Agent, Standing},
    draft::DraftOutcome,
    requests::request_choices,
};
use super::{
    attachments::{self, ClipboardContent},
    commands,
    completion::{self, Action as CompletionAction, Completion},
    editor::{Editor, Trigger},
    osc,
    picker::{Picker, TabMode},
    render, theme,
    transcript::{Ingested, Transcript},
};

pub const THREADS: &str = "Threads";
const QUIT_WINDOW: Duration = Duration::from_secs(1);
pub const FILE_LIMIT: u16 = 12;

#[derive(Debug, Clone)]
pub struct Context {
    pub same_host: bool,
    pub environment: String,
    pub cwd: PathBuf,
}

pub use viz_client::placement::LaunchSettings as Settings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    Edit(String),
    PasteClipboard,
}

#[derive(Debug)]
pub struct Submitted {
    thread: Option<ThreadId>,
    draft: DraftData,
    attachments: Vec<DraftAttachment>,
    fingerprint: [u8; 32],
}

#[derive(Debug)]
pub enum Update {
    Submitted {
        id: IdempotencyKey,
        outcome: SubmissionOutcome,
    },
    Imported(Launched),
    History {
        thread: ThreadId,
        before: EntryId,
        page: EntryPage,
    },
    Diff {
        thread: ThreadId,
        diff: GitDiff,
    },
    Harnesses {
        generation: u64,
        harnesses: Vec<Harness>,
    },
    HarnessOptions {
        generation: u64,
        harness: Harness,
    },
    Environments(Vec<Environment>),
    Files {
        generation: u64,
        files: Vec<FileSearchMatch>,
    },
    Unqueued {
        thread: ThreadId,
        input: QueuedInput,
        edit: bool,
    },
    RequestBody {
        thread: ThreadId,
        request: HarnessRequestId,
        body: Result<RequestBody, String>,
    },
    Hydrated {
        thread: ThreadId,
        entry: EntryId,
        data: Result<(u64, Box<EntryData>), String>,
    },
    Worktrees(Vec<Worktree>),
    Branches {
        branches: Vec<GitBranch>,
        default: Option<String>,
    },
    WorktreeRemoved {
        path: String,
    },
    WorktreeDirty {
        path: String,
    },
    HarnessSessions(options::ImportPage),
    Search {
        query: String,
        hits: Vec<SearchHit>,
    },
    Draft(DraftOutcome),
    Done,
    Failed {
        action: &'static str,
        error: String,
    },
}

pub type Pick = Picker<Choice>;

#[derive(Debug, Clone)]
pub enum Choice {
    Thread(ThreadId),
    Option {
        id: String,
        category: Option<String>,
        value: OptionValue,
    },
    Setting(String),
    HarnessModel {
        harness: String,
        model: Option<String>,
        model_name: Option<String>,
    },
    Worktree(WorktreeTarget),
    PickBranch {
        project: String,
    },
    PickRemoveWorktree(Vec<Worktree>),
    RemoveWorktree {
        path: String,
        force: bool,
    },
    ImportHarness(String),
    ImportSession(options::ImportChoice),
    MoreSessions {
        harness: String,
        project: Option<String>,
        cursor: String,
    },
    Environment(String),
    Detach(Option<usize>),
    Unqueue {
        run: RunId,
        edit: bool,
    },
    Delete(ThreadId),
    ChildThread(ThreadId),
    CancelChild(ThreadId),
    Cancel,
}

#[derive(Debug)]
pub struct Answering {
    pub request: HarnessRequestId,
    pub body: RequestBody,
    pub selected: usize,
    pub field: usize,
    pub chosen: Vec<String>,
    pub values: BTreeMap<String, FormValue>,
    pub error: Option<String>,
}

pub struct Connect {
    pub session: viz_client::SessionId,
    pub environments: Vec<Environment>,
    pub harnesses: Vec<Harness>,
    pub workspace: viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>,
    pub watched: Option<ConnectedThread>,
}

struct Connection {
    session: viz_client::SessionId,
    same_host: bool,
    environments: Vec<Environment>,
    harnesses: Vec<Harness>,
    workspace: viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>,
    thread: Option<ConnectedThread>,
}

pub struct App {
    pub ctx: Context,
    pub settings: Settings,
    pub workspace: Option<WorkspaceReplica>,
    pub harnesses: Vec<Harness>,
    pub environments: Vec<Environment>,
    pub thread: Option<ThreadId>,
    pub state: Option<ThreadState>,
    pub transcript: Transcript,
    pub editor: Editor,
    pub pick: Option<Pick>,
    pub waiting: Waiting,
    pub completion: Option<Completion>,
    pub answering: Option<Answering>,
    pub loading_request: Option<HarnessRequestId>,
    pub options: render::Options,
    pub attachments: Vec<DraftAttachment>,
    pub resume_view: ResumeView,
    pub model_tab: usize,
    pub import: ImportBrowser,
    pub git: Option<GitStatus>,
    pub watch_id: Option<WatchId>,
    pub git_watch: Option<WatchId>,
    pub files_generation: u64,
    pub harness_generation: u64,
    pub harnesses_listed: u64,
    pub screen: Screen,
    pub control: Vec<String>,
    pub launching: bool,
    pub submissions: HashMap<IdempotencyKey, Submitted>,
    pub retry: Option<(IdempotencyKey, [u8; 32])>,
    pub pending_prompt: Option<String>,
    pub quit_armed: Option<Instant>,
    pub focused: bool,
    pub offline: Option<String>,
    pub run_started: Option<Instant>,
    pub frame: usize,
    pub last_answer: Option<String>,
    pub cost: Option<UsageCost>,
    pub notice: Option<(String, Instant)>,
    pub title_shown: Option<String>,
    pub editor_width: u16,
    pub draft: draft::DraftState,
    pub handle: SessionHandle,
    pub session: Option<viz_client::SessionId>,
    /// The thread whose watch is installed or was last requested.
    pub watch: Option<ThreadId>,
    pub updates: mpsc::UnboundedSender<(viz_client::SessionId, Update)>,
    pub quit: Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Screen {
    #[default]
    Keep,
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quit {
    #[default]
    Running,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Waiting {
    #[default]
    None,
    Environments,
}

impl App {
    pub fn new(
        ctx: Context,
        settings: Settings,
        handle: SessionHandle,
        updates: mpsc::UnboundedSender<(viz_client::SessionId, Update)>,
    ) -> Self {
        let session = handle.live().map(|live| live.session);
        Self {
            ctx,
            settings,
            workspace: None,
            harnesses: Vec::new(),
            environments: Vec::new(),
            thread: None,
            state: None,
            transcript: Transcript::default(),
            editor: Editor::default(),
            pick: None,
            waiting: Waiting::None,
            completion: None,
            answering: None,
            loading_request: None,
            options: render::Options {
                thinking: false,
                tools: false,
            },
            attachments: Vec::new(),
            resume_view: ResumeView::Project,
            model_tab: 0,
            import: ImportBrowser::default(),
            git: None,
            watch_id: None,
            git_watch: None,
            files_generation: 0,
            harness_generation: 0,
            harnesses_listed: 0,
            screen: Screen::Keep,
            control: Vec::new(),
            launching: false,
            submissions: HashMap::new(),
            retry: None,
            pending_prompt: None,
            quit_armed: None,
            focused: true,
            offline: None,
            run_started: None,
            frame: 0,
            last_answer: None,
            cost: None,
            notice: None,
            title_shown: None,
            editor_width: 80,
            draft: draft::DraftState::default(),
            handle,
            session,
            watch: None,
            updates,
            quit: Quit::Running,
        }
    }

    pub fn animating(&self) -> bool {
        self.working()
            || self.launching
            || self.offline.is_some()
            || agents::active_agents(self) > 0
    }

    pub fn working(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.status == ThreadStatus::Working)
    }

    pub fn summary(&self) -> Option<&ThreadSummary> {
        let thread = self.thread?;
        self.workspace.as_ref()?.summary(thread)
    }

    pub fn title(&self) -> Option<&str> {
        self.summary()
            .map(|summary| summary.title.as_str())
            .or(self.settings.title.as_deref())
    }

    pub fn request(&self) -> Option<&RunRequest> {
        self.state
            .as_ref()?
            .requests
            .iter()
            .find(|request| matches!(request.state, RequestState::Pending))
    }

    pub fn request_loading(&self) -> bool {
        self.request()
            .is_some_and(|request| self.loading_request == Some(request.id))
    }

    pub fn harness(&self) -> Option<&Harness> {
        if let Some(state) = &self.state {
            return self
                .harnesses
                .iter()
                .find(|harness| harness.id == state.harness);
        }
        let project = self
            .settings
            .project
            .as_deref()
            .and_then(|path| self.workspace.as_ref()?.project(path));
        placement::launch_harness(self.settings.harness.as_deref(), project, &self.harnesses)
    }

    pub fn open(&mut self, thread: Option<ThreadId>, pick: bool) {
        if let Some(thread) = thread {
            self.switch_to(thread, None);
        } else if pick {
            options::open_threads(self);
        }
    }

    fn apply_workspace(
        &mut self,
        snapshot: viz_client::protocol::Snapshot<viz_client::protocol::WorkspaceSnapshot>,
    ) {
        let missing = self.thread.is_some_and(|thread| {
            !snapshot
                .state
                .threads
                .iter()
                .any(|summary| summary.id == thread)
        });
        self.workspace = Some(WorkspaceReplica::from_snapshot(
            snapshot.seq,
            snapshot.state,
        ));
        if missing {
            self.clear_thread();
        }
        draft::on_directory(self);
        if self
            .pick
            .as_ref()
            .is_some_and(|picker| picker.mode == TabMode::Threads)
        {
            options::open_threads(self);
        }
    }

    pub fn on_change(&mut self, change: Change) {
        match change {
            Change::Workspace { seq, changes } => {
                let removed = changes.iter().any(|change| {
                    matches!(change, WorkspaceChange::ThreadRemoved { thread } if Some(thread) == self.thread.as_ref())
                });
                if let Some(workspace) = &mut self.workspace {
                    workspace.apply_batch(seq, changes);
                }
                if removed {
                    self.clear_thread();
                }
                draft::on_directory(self);
            }
            Change::ThreadSnapshot {
                request,
                thread,
                state,
            } if Some(request) == self.watch_id && Some(thread) == self.thread => {
                let state = *state;
                let ingested =
                    self.transcript
                        .baseline(state.page, state.state.live.as_ref(), state.resumed);
                self.set_state(state.state);
                self.apply_ingested(ingested);
                draft::load_draft(self, thread);
            }
            Change::Thread {
                request,
                thread,
                change,
            } if Some(request) == self.watch_id && Some(thread) == self.thread => match change {
                ThreadChange::Upsert(entries) => {
                    let ingested = self.transcript.append(entries);
                    self.apply_ingested(ingested);
                }
                ThreadChange::State(state) => self.set_state(*state),
                ThreadChange::Live(delta) => self.transcript.live(delta),
                ThreadChange::Reset | ThreadChange::Cursor => {}
            },
            Change::Git {
                request,
                thread,
                status,
            } if Some(request) == self.git_watch && Some(thread) == self.thread => {
                self.git = status;
            }
            Change::Harnesses => self.reload_harnesses(),
            Change::ThreadSnapshot { .. } | Change::Thread { .. } | Change::Git { .. } => {}
        }
    }

    pub fn session_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Connected {
                session,
                hello,
                same_host,
                environments,
                harnesses,
                workspace,
                thread,
            } if self.ctx.environment == hello.environment => {
                self.connected(Connection {
                    session,
                    same_host,
                    environments,
                    harnesses,
                    workspace,
                    thread,
                });
            }
            SessionEvent::Change { session, change } if self.session == Some(session) => {
                self.on_change(change);
            }
            SessionEvent::WatchThreadFailed {
                session,
                request,
                thread,
                previous,
                error,
            } if self.session == Some(session) => {
                self.watch_failed(request, thread, previous, &error);
            }
            SessionEvent::WatchGitFailed {
                session,
                request,
                thread,
                error,
            } if self.session == Some(session) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "couldn't watch the checkout"
                );
                if self.git_watch == Some(request) && self.thread == Some(thread) {
                    self.git_watch = None;
                    self.git = None;
                }
            }
            SessionEvent::Disconnected { error, .. } => {
                self.offline = Some(viz_client::report(&error));
            }
            SessionEvent::Fatal(detail) => self.offline = Some(detail),
            SessionEvent::Endpoint(_)
            | SessionEvent::Connected { .. }
            | SessionEvent::Change { .. }
            | SessionEvent::WatchThreadFailed { .. }
            | SessionEvent::WatchGitFailed { .. } => {}
        }
    }

    fn connected(&mut self, connection: Connection) {
        self.session = Some(connection.session);
        self.offline = None;
        self.ctx.same_host = connection.same_host;
        self.watch = connection.thread.as_ref().map(|baseline| baseline.thread);
        self.watch_id = connection.thread.as_ref().map(|baseline| baseline.request);
        if self.thread.is_none() && self.settings.project.is_none() {
            let (project, register) = placement::resolve(
                &connection.workspace.state.projects,
                &self.ctx.cwd,
                None,
                connection.same_host,
            );
            self.settings.project = project;
            self.settings.register = register;
        }
        draft::retry_draft_writes(self);
        self.apply_workspace(connection.workspace);
        let generation = options::next_harness_generation(self);
        self.on_harnesses(generation, connection.harnesses);
        self.on_environments(connection.environments);
        if let Some(baseline) = connection.thread {
            self.on_change(Change::ThreadSnapshot {
                request: baseline.request,
                thread: baseline.thread,
                state: baseline.state,
            });
        }
        if let Some(selected) = self.thread {
            self.watch_thread(selected);
        } else if self.watch.is_some() {
            self.watch = None;
            self.handle.unwatch_thread();
        }
    }

    pub fn begin(&mut self, connect: Connect, resume_latest: bool) {
        let Connect {
            session,
            environments,
            harnesses,
            workspace,
            watched,
        } = connect;
        self.session = Some(session);
        self.apply_workspace(workspace);
        let generation = options::next_harness_generation(self);
        self.on_harnesses(generation, harnesses);
        self.on_environments(environments);
        if let Some(baseline) = watched {
            // The handshake already installed this watch; adopt its baseline
            // instead of asking for a second one.
            self.thread = Some(baseline.thread);
            self.watch = Some(baseline.thread);
            self.watch_id = Some(baseline.request);
            self.on_change(Change::ThreadSnapshot {
                request: baseline.request,
                thread: baseline.thread,
                state: baseline.state,
            });
            // Adopting the handshake baseline still needs checkout status for
            // this thread; the connection task only restores watches it owns.
            self.git = None;
            self.git_watch = Some(self.handle.watch_git(baseline.thread));
        }
        if resume_latest && self.thread.is_none() {
            self.say(Line::styled(
                "No earlier thread here; starting a new one",
                theme::dim(),
            ));
        }
    }

    fn watch_failed(
        &mut self,
        request: WatchId,
        thread: ThreadId,
        previous: Option<ThreadId>,
        error: &Error,
    ) {
        if self.watch_id != Some(request) || self.thread != Some(thread) {
            return;
        }
        self.on_failed("open the thread", &viz_client::report(error));
        self.watch = None;
        self.watch_id = None;
        if let Some(previous) = previous {
            self.open(Some(previous), false);
        } else {
            command::start_new(self, "── new thread ──");
        }
    }

    pub fn reset_for_environment(&mut self, environment: &str) {
        environment.clone_into(&mut self.ctx.environment);
        self.ctx.same_host = false;
        self.settings = Settings::default();
        self.thread = None;
        self.state = None;
        self.workspace = None;
        self.harnesses.clear();
        self.answering = None;
        self.pick = None;
        self.completion = None;
        self.editor.clear_references();
        self.attachments.clear();
        self.git = None;
        self.watch_id = None;
        self.git_watch = None;
        self.run_started = None;
        self.cost = None;
        self.last_answer = None;
        self.pending_prompt = None;
        self.launching = false;
        self.draft = draft::DraftState::default();
        self.transcript.reset();
        self.screen = Screen::Reset;
        self.session = None;
        self.watch = None;
        self.handle.switch_environment(environment.to_owned(), None);
        self.say(Line::styled(
            format!("── environment: {environment} ──"),
            theme::dim(),
        ));
    }

    pub fn on_update(&mut self, session: viz_client::SessionId, update: Update) {
        if self.session != Some(session) {
            return;
        }
        match update {
            Update::Submitted { id, outcome } => self.on_submitted(id, outcome),
            Update::Imported(launched) => self.on_imported(launched),
            Update::History {
                thread,
                before,
                page,
            } => self.on_history(thread, before, page),
            Update::Diff { thread, diff } => self.on_diff(thread, &diff),
            Update::Harnesses {
                generation,
                harnesses,
            } => self.on_harnesses(generation, harnesses),
            Update::HarnessOptions {
                generation,
                harness,
            } => self.on_harness_options(generation, harness),
            Update::Environments(environments) => self.on_environments(environments),
            Update::Files { generation, files } => self.on_files(generation, files),
            Update::Unqueued {
                thread,
                input,
                edit,
            } => queue::on_unqueued(self, thread, &input, edit),
            Update::RequestBody {
                thread,
                request,
                body,
            } => self.on_request_body(thread, request, body),
            Update::Hydrated {
                thread,
                entry,
                data,
            } => self.on_hydrated(thread, entry, data),
            Update::Worktrees(worktrees) => options::pick_worktree(self, &worktrees),
            Update::Branches { branches, default } => {
                options::pick_branches(self, branches, default.as_deref());
            }
            Update::WorktreeDirty { path } => options::confirm_force_remove_worktree(self, path),
            Update::HarnessSessions(page) => options::show_import_sessions(self, page),
            Update::Search { query, hits } => options::pick_search(self, &query, hits),
            Update::WorktreeRemoved { path } => {
                self.say(Line::styled(
                    format!("Removed worktree {path}"),
                    theme::dim(),
                ));
            }
            Update::Draft(outcome) => draft::on_draft(self, outcome),
            Update::Done => {}
            Update::Failed { action, error } => self.on_failed(action, &error),
        }
    }

    fn on_imported(&mut self, launched: Launched) {
        self.switch_to(launched.thread, None);
        self.flash("Imported session");
    }

    fn on_diff(&mut self, thread: ThreadId, diff: &GitDiff) {
        if self.thread == Some(thread) {
            command::show_patches(self, diff);
        }
    }

    fn on_history(&mut self, thread: ThreadId, before: EntryId, page: EntryPage) {
        if self.thread == Some(thread) {
            let ingested = self.transcript.older(before, page);
            self.apply_ingested(ingested);
        }
    }

    fn on_harnesses(&mut self, generation: u64, harnesses: Vec<Harness>) {
        if generation > self.harnesses_listed {
            self.harnesses_listed = generation;
            self.harnesses = harnesses;
            options::maybe_fetch_harness_options(self);
        }
    }

    fn on_harness_options(&mut self, generation: u64, harness: Harness) {
        if generation > self.harnesses_listed
            && let Some(entry) = self
                .harnesses
                .iter_mut()
                .find(|entry| entry.id == harness.id)
        {
            *entry = harness;
        }
    }

    fn on_environments(&mut self, environments: Vec<Environment>) {
        let open = self.waiting == Waiting::Environments;
        self.waiting = Waiting::None;
        self.environments = environments;
        if open {
            options::open_environments(self);
        }
    }

    fn on_files(&mut self, generation: u64, files: Vec<FileSearchMatch>) {
        if generation == self.files_generation
            && let Some(token) = self.editor.completion_token()
            && token.trigger == Trigger::File
        {
            let items = completion::match_files(files);
            self.completion = Completion::new(Trigger::File, token.range, items);
        }
    }

    pub fn on_failed(&mut self, action: &'static str, error: &str) {
        self.say(Line::styled(
            format!("✗ Couldn’t {action}: {error}"),
            theme::error(),
        ));
    }

    fn set_state(&mut self, state: ThreadState) {
        let was = self.state.as_ref().map(|state| state.status);
        if was == Some(ThreadStatus::Working) && state.status == ThreadStatus::Idle {
            self.notify("finished");
        }
        if state.status == ThreadStatus::Failed
            && was.is_some_and(|was| was != ThreadStatus::Failed)
        {
            self.notify("failed");
        }
        if state.status == ThreadStatus::Working {
            self.run_started.get_or_insert_with(Instant::now);
        } else {
            self.run_started = None;
        }
        self.state = Some(state);
        self.open_pending();
    }

    fn open_pending(&mut self) {
        let Some(thread) = self.thread else {
            self.loading_request = None;
            self.answering = None;
            return;
        };
        let Some(request) = self.request() else {
            self.loading_request = None;
            self.answering = None;
            return;
        };
        let id = request.id;
        let Some(body) = request.body.inline().cloned() else {
            self.answering = None;
            if self.loading_request != Some(id) && self.fetch_request_body(thread, id) {
                self.loading_request = Some(id);
            }
            return;
        };
        self.loading_request = None;
        if self.answering.as_ref().map(|answering| answering.request) != Some(id) {
            let message = match &body {
                RequestBody::Question { message, .. } => message.clone(),
            };
            self.answering = Some(Answering {
                request: id,
                body,
                selected: 0,
                field: 0,
                chosen: Vec::new(),
                values: BTreeMap::new(),
                error: None,
            });
            self.notify(&message);
        }
    }

    fn on_request_body(
        &mut self,
        thread: ThreadId,
        request: HarnessRequestId,
        body: Result<RequestBody, String>,
    ) {
        if self.loading_request != Some(request) {
            return;
        }
        self.loading_request = None;
        if self.thread != Some(thread) {
            return;
        }
        match body {
            Ok(body) => {
                if let Some(stored) = self.state.as_mut().and_then(|state| {
                    state
                        .requests
                        .iter_mut()
                        .find(|stored| stored.id == request)
                }) {
                    stored.body = RequestBodyView::Inline(body);
                }
                self.open_pending();
            }
            Err(error) => self.on_failed("load the question", &error),
        }
    }

    fn apply_ingested(&mut self, ingested: Ingested) {
        if ingested.prompt_committed {
            self.pending_prompt = None;
        }
        if let Some(answer) = ingested.last_answer {
            self.last_answer = Some(answer);
        }
        if let Some(cost) = ingested.cost {
            self.cost = Some(cost);
        }
        if let Some(thread) = self.thread {
            if let Some(before) = ingested.older {
                self.load_history(thread, before);
            }
            for request in ingested.hydrate {
                self.hydrate(thread, request.entry);
            }
        }
    }

    fn on_hydrated(
        &mut self,
        thread: ThreadId,
        entry: EntryId,
        data: Result<(u64, Box<EntryData>), String>,
    ) {
        if self.thread != Some(thread) {
            return;
        }
        match data {
            Ok((rev, data)) => {
                if let Some(answer) = self.transcript.hydrate(entry, rev, *data) {
                    self.last_answer = Some(answer);
                }
            }
            Err(error) => tracing::debug!(%error, "couldn't fetch a full entry"),
        }
    }

    pub fn say(&mut self, line: Line<'static>) {
        self.transcript.push_note(vec![line]);
    }

    pub fn say_lines(&mut self, lines: Vec<Line<'static>>) {
        self.transcript.push_note(lines);
    }

    pub fn flash(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn notify(&mut self, what: &str) {
        if !self.focused {
            let title = self.title().unwrap_or("viz").to_owned();
            self.control.push(osc::notify(&format!("{title} {what}")));
        }
    }

    pub fn reports(&mut self) -> Vec<String> {
        let mut out = std::mem::take(&mut self.control);
        let title = self
            .title()
            .map_or_else(|| "viz".to_owned(), |title| format!("viz · {title}"));
        if self.title_shown.as_deref() != Some(title.as_str()) {
            out.push(osc::title(&title));
            self.title_shown = Some(title);
        }
        out
    }

    pub fn live(&self) -> Option<LiveConnection> {
        self.handle
            .live()
            .filter(|live| self.session == Some(live.session))
    }

    pub fn fetch<F>(&mut self, action: &'static str, start: impl FnOnce(Client) -> F)
    where
        F: Future<Output = Result<Update, Error>> + Send + 'static,
    {
        let Some(live) = self.live() else {
            self.on_failed(action, "not connected");
            return;
        };
        let future = start(live.client);
        let updates = self.updates.clone();
        tokio::spawn(async move {
            let update = match future.await {
                Ok(update) => update,
                Err(error) => Update::Failed {
                    action,
                    error: viz_client::report(&error),
                },
            };
            if updates.send((live.session, update)).is_err() {
                tracing::debug!("the TUI event loop has ended");
            }
        });
    }

    pub fn fetch_quiet<F>(&self, start: impl FnOnce(Client) -> F)
    where
        F: Future<Output = Result<Update, Error>> + Send + 'static,
    {
        let Some(live) = self.live() else {
            return;
        };
        let future = start(live.client);
        let updates = self.updates.clone();
        tokio::spawn(async move {
            let Ok(update) = future.await else {
                return;
            };
            if updates.send((live.session, update)).is_err() {
                tracing::debug!("the TUI event loop has ended");
            }
        });
    }

    pub fn done_request<M>(&mut self, action: &'static str, params: M)
    where
        M: Method + Send + 'static,
    {
        self.fetch(action, move |client| async move {
            client.request(&params).await?;
            Ok(Update::Done)
        });
    }

    fn reload_harnesses(&mut self) {
        let generation = options::next_harness_generation(self);
        self.fetch("list harnesses", move |client| async move {
            let list = client.request(&ListHarnesses {}).await?;
            Ok(Update::Harnesses {
                generation,
                harnesses: list.harnesses,
            })
        });
    }

    fn fetch_request_body(&mut self, thread: ThreadId, request: HarnessRequestId) -> bool {
        let Some(live) = self.live() else {
            self.on_failed("load the question", "not connected");
            return false;
        };
        let updates = self.updates.clone();
        tokio::spawn(async move {
            let body = content::request_body(&live.client, thread, request)
                .await
                .map_err(|error| viz_client::report(&error));
            if updates
                .send((
                    live.session,
                    Update::RequestBody {
                        thread,
                        request,
                        body,
                    },
                ))
                .is_err()
            {
                tracing::debug!("the TUI event loop has ended");
            }
        });
        true
    }

    fn load_history(&mut self, thread: ThreadId, before: EntryId) {
        self.fetch("load earlier history", move |client| async move {
            let page = client
                .request(&ListEntries {
                    thread,
                    anchor: EntryAnchor::Before { entry: before },
                    limit: Some(limits::MAX_PAGE_LIMIT),
                })
                .await?;
            Ok(Update::History {
                thread,
                before,
                page,
            })
        });
    }

    fn hydrate(&mut self, thread: ThreadId, entry: EntryId) {
        self.fetch("fetch the full entry", move |client| async move {
            let limit = usize::try_from(limits::AUTO_HYDRATE_ENTRY_BYTES).unwrap_or(usize::MAX);
            let data = match content::entry_revisioned(&client, thread, entry, limit).await {
                Ok((rev, bytes)) => serde_json::from_slice::<EntryData>(&bytes)
                    .map(|data| (rev, Box::new(data)))
                    .map_err(|error| viz_client::report(&error)),
                Err(error) => Err(viz_client::report(&error)),
            };
            Ok(Update::Hydrated {
                thread,
                entry,
                data,
            })
        });
    }

    fn fetch_files(&mut self, root: FileRoot, query: String, generation: u64) {
        self.fetch("search files", move |client| async move {
            let list = client
                .request(&SearchFiles {
                    root,
                    query,
                    limit: Some(FILE_LIMIT),
                })
                .await?;
            Ok(Update::Files {
                generation,
                files: list.files,
            })
        });
    }

    fn search_threads(&mut self, query: String) {
        self.fetch("search", move |client| async move {
            let found = client
                .request(&SearchThreads {
                    query: query.clone(),
                    limit: Some(50),
                })
                .await?;
            Ok(Update::Search {
                query,
                hits: found.hits,
            })
        });
    }

    fn fetch_environments(&mut self) {
        self.fetch("list environments", |client| async move {
            let list = client.request(&ListEnvironments {}).await?;
            Ok(Update::Environments(list.environments))
        });
    }

    fn fetch_worktrees(&mut self, project: String) {
        self.fetch("list worktrees", move |client| async move {
            let list = client.request(&ListWorktrees { project }).await?;
            Ok(Update::Worktrees(list.worktrees))
        });
    }

    fn fetch_branches(&mut self, project: String) {
        self.fetch("list branches", move |client| async move {
            let mut branches = Vec::new();
            let mut default = None;
            let mut offset = Some(0);
            while let Some(next) = offset {
                let page = client
                    .request(&ListBranches {
                        project: project.clone(),
                        query: None,
                        offset: Some(next),
                        limit: Some(200),
                    })
                    .await?;
                if default.is_none() {
                    default = page.default;
                }
                branches.extend(page.branches);
                offset = page.next;
            }
            Ok(Update::Branches { branches, default })
        });
    }

    fn remove_worktree(&mut self, params: RemoveWorktree) {
        let path = params.path.clone();
        let force = params.force;
        self.fetch("remove the worktree", move |client| async move {
            match client.request(&params).await {
                Ok(_) => Ok(Update::WorktreeRemoved { path }),
                Err(Error::Rpc {
                    git_failure: Some(viz_client::protocol::GitFailure::Dirty),
                    ..
                }) if !force => Ok(Update::WorktreeDirty { path }),
                Err(error) => Err(error),
            }
        });
    }

    fn fetch_harness_sessions(
        &mut self,
        harness: String,
        project: Option<String>,
        cursor: Option<String>,
    ) {
        let append = cursor.is_some();
        self.fetch("list saved sessions", move |client| async move {
            let res = client
                .request(&ListHarnessSessions {
                    harness: harness.clone(),
                    project,
                    cursor,
                })
                .await?;
            Ok(Update::HarnessSessions(options::ImportPage {
                harness,
                supported: res.supported,
                sessions: res.sessions,
                next: res.next,
                append,
            }))
        });
    }

    fn import_session(&mut self, params: ImportSession) {
        self.fetch("import the session", move |client| async move {
            client.request(&params).await.map(Update::Imported)
        });
    }

    fn unqueue_request(&mut self, thread: ThreadId, run: RunId, edit: bool) {
        let action = if edit {
            "edit the queued message"
        } else {
            "remove the queued message"
        };
        self.fetch(action, move |client| async move {
            let input = client.request(&RemoveQueuedInput { thread, run }).await?;
            Ok(Update::Unqueued {
                thread,
                input,
                edit,
            })
        });
    }

    fn clear_thread(&mut self) {
        self.thread = None;
        self.state = None;
        self.transcript = Transcript::default();
        self.git = None;
        self.watch_id = None;
        self.git_watch = None;
    }

    pub fn watch_thread(&mut self, thread: ThreadId) {
        if self.watch != Some(thread) {
            self.watch = Some(thread);
            self.watch_id = Some(self.handle.watch_thread(thread));
        }
        self.git = None;
        self.git_watch = Some(self.handle.watch_git(thread));
    }

    pub fn remaining_attachment_bytes(&self) -> usize {
        let used: usize = self.attachments.iter().map(|att| att.bytes.len()).sum();
        limits::ATTACHMENT_TOTAL_BYTES.saturating_sub(used)
    }

    pub fn attach_command(&mut self, args: &str) {
        let trimmed = args.trim();
        if trimmed.is_empty() {
            self.flash("Usage: /attach <path> (or press ctrl+v / drop files)");
            return;
        }
        let words = shlex::split(trimmed).unwrap_or_else(|| vec![trimmed.to_owned()]);
        let paths: Vec<PathBuf> = words
            .iter()
            .map(|word| attachments::resolve_path(word, &self.ctx.cwd))
            .collect();
        self.attach_files(&paths);
    }

    pub fn attach_files(&mut self, paths: &[PathBuf]) {
        let (loaded, errors) = attachments::load_files(paths, self.remaining_attachment_bytes());
        self.add_attachments(loaded, errors);
    }

    fn add_attachments(&mut self, loaded: Vec<DraftAttachment>, errors: Vec<String>) {
        let images_unsupported = self
            .state
            .as_ref()
            .is_some_and(|state| !state.attachments.images);
        let mut added = Vec::new();
        for att in loaded {
            if images_unsupported && att.mime.starts_with("image/") {
                self.flash(format!(
                    "{}: this harness does not accept image attachments",
                    att.name
                ));
                continue;
            }
            added.push(format!(
                "{} ({})",
                att.name,
                present::format_bytes(att.bytes.len() as u64)
            ));
            self.attachments.push(att);
        }
        if !added.is_empty() {
            self.flash(format!("Attached {}", added.join(", ")));
        }
        for error in errors {
            self.say(Line::styled(format!("✗ {error}"), theme::error()));
        }
    }

    pub fn on_clipboard(&mut self, content: ClipboardContent) {
        match content {
            ClipboardContent::Attachments(loaded) => self.add_attachments(loaded, Vec::new()),
            ClipboardContent::Text(text) => {
                self.editor.paste(&text);
                self.refresh_completion();
            }
            ClipboardContent::Empty => self.flash("Nothing to paste from clipboard"),
            ClipboardContent::Error(error) => self.flash(error),
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(pick) = &mut self.pick {
            let query = format!("{}{}", pick.query(), text.replace(['\n', '\r'], " "));
            pick.set_query(query);
            return;
        }
        if let Some(paths) = attachments::parse_pasted_paths(text, &self.ctx.cwd) {
            self.attach_files(&paths);
            return;
        }
        self.editor.paste(text);
        self.refresh_completion();
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return self.interrupt_key();
        }
        self.quit_armed = None;
        if self.pick.is_some() {
            options::pick_key(self, key);
            return Action::None;
        }
        if self.answering.is_some() && requests::request_key(self, key) {
            return Action::None;
        }
        if self.answering.is_none()
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self
                .request()
                .is_some_and(|request| matches!(request.body, RequestBodyView::Deferred { .. }))
        {
            self.open_pending();
            return Action::None;
        }
        self.editor_key(key)
    }

    fn interrupt_key(&mut self) -> Action {
        if self.pick.take().is_some() {
            return Action::None;
        }
        if !self.editor.is_empty() || !self.attachments.is_empty() {
            self.editor.clear();
            self.attachments.clear();
            self.completion = None;
            return Action::None;
        }
        if self.quit_armed.is_some_and(|at| at.elapsed() < QUIT_WINDOW) {
            self.quit = Quit::Quit;
            return Action::None;
        }
        self.quit_armed = Some(Instant::now());
        self.flash("Press ctrl+c again to quit");
        Action::None
    }

    fn editor_key(&mut self, key: KeyEvent) -> Action {
        if self.completion.is_some() && self.completion_key(key) {
            return Action::None;
        }
        if let Some(action) = self.editor_control_key(key) {
            self.refresh_completion();
            return action;
        }
        if self.editor_move(key) {
            self.refresh_completion();
        }
        Action::None
    }

    fn editor_move(&mut self, key: KeyEvent) -> bool {
        let width = usize::from(self.editor_width);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Up && alt {
            queue::edit_last_queued(self);
        } else if key.code == KeyCode::Up {
            if !self.editor.up(width) {
                self.editor.history_previous();
            }
        } else if key.code == KeyCode::Down {
            if !self.editor.down(width) {
                self.editor.history_next();
            }
        } else if key.code == KeyCode::Left {
            if ctrl || alt {
                self.editor.word_left();
            } else {
                self.editor.left();
            }
        } else if key.code == KeyCode::Right {
            if ctrl || alt {
                self.editor.word_right();
            } else {
                self.editor.right();
            }
        } else if key.code == KeyCode::Home {
            self.editor.line_start();
        } else if key.code == KeyCode::End {
            self.editor.line_end();
        } else if key.code == KeyCode::Backspace {
            if ctrl || alt {
                self.editor.delete_word_back();
            } else {
                self.editor.backspace();
            }
        } else if key.code == KeyCode::Delete {
            if alt {
                self.editor.delete_word_forward();
            } else {
                self.editor.delete();
            }
        } else if key.code == KeyCode::Char('d') && alt {
            self.editor.delete_word_forward();
        } else if key.code == KeyCode::Tab {
            self.editor_tab();
        } else if let KeyCode::Char(ch) = key.code
            && !ctrl
            && !alt
        {
            let mut buffer = [0; 4];
            self.editor.insert(ch.encode_utf8(&mut buffer));
        } else {
            return false;
        }
        true
    }

    fn editor_control_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if let KeyCode::Char(ch) = key.code {
            return if ctrl {
                self.control_char(ch)
            } else if alt {
                match ch {
                    'b' => {
                        self.editor.word_left();
                        Some(Action::None)
                    }
                    'f' => {
                        self.editor.word_right();
                        Some(Action::None)
                    }
                    _ => None,
                }
            } else {
                None
            };
        }
        if key.code == KeyCode::Enter && (shift || alt) {
            self.editor_newline();
        } else if key.code == KeyCode::Enter {
            self.editor_enter();
        } else if key.code == KeyCode::Esc {
            if self.working() {
                self.stop();
            }
        } else if key.code == KeyCode::BackTab {
            self.editor_backtab();
        } else {
            return None;
        }
        Some(Action::None)
    }

    fn control_char(&mut self, ch: char) -> Option<Action> {
        match ch {
            'j' => self.editor_newline(),
            'd' => {
                if self.editor.is_empty() {
                    self.quit = Quit::Quit;
                } else {
                    self.editor.delete();
                }
            }
            'g' => {
                self.completion = None;
                return Some(Action::Edit(self.editor.text().to_owned()));
            }
            'v' => return Some(Action::PasteClipboard),
            'p' => options::cycle_model(self),
            'l' => options::open_models(self),
            'r' => options::open_threads(self),
            't' => {
                self.options.thinking = !self.options.thinking;
                self.flash(if self.options.thinking {
                    "Showing thinking"
                } else {
                    "Hiding thinking"
                });
            }
            'o' => {
                self.options.tools = !self.options.tools;
                self.flash(if self.options.tools {
                    "Expanded tool output"
                } else {
                    "Collapsed tool output"
                });
            }
            'b' => self.editor.left(),
            'f' => self.editor.right(),
            'a' => self.editor.line_start(),
            'e' => self.editor.line_end(),
            'w' => self.editor.delete_word_back(),
            'h' => self.editor.backspace(),
            'u' => self.editor.kill_to_line_start(),
            'k' => self.editor.kill_to_line_end(),
            _ => return None,
        }
        Some(Action::None)
    }

    fn editor_outline(&self) -> viz_draft_markdown::Outline {
        let text = self.editor.text();
        let mentions = self.editor.mention_ranges();
        viz_draft_markdown::Outline::parse(text, &mentions)
    }

    fn editor_enter(&mut self) {
        let cursor = self.editor.cursor();
        let outline = self.editor_outline();
        if let Some(rep) = outline.enter_edit(
            self.editor.text(),
            cursor..cursor,
            viz_draft_markdown::EnterMode::Plain,
        ) {
            self.editor
                .apply_replacement(rep.range, &rep.text, rep.selection.end);
        } else {
            self.submit();
        }
    }

    fn editor_newline(&mut self) {
        let cursor = self.editor.cursor();
        let outline = self.editor_outline();
        if let Some(rep) = outline.enter_edit(
            self.editor.text(),
            cursor..cursor,
            viz_draft_markdown::EnterMode::Newline,
        ) {
            self.editor
                .apply_replacement(rep.range, &rep.text, rep.selection.end);
        } else {
            self.editor.insert("\n");
        }
    }

    fn editor_tab(&mut self) {
        let cursor = self.editor.cursor();
        let outline = self.editor_outline();
        match outline.tab_edit(
            self.editor.text(),
            cursor..cursor,
            viz_draft_markdown::IndentDirection::Indent,
        ) {
            viz_draft_markdown::TabOutcome::Replace(rep) => {
                self.editor
                    .apply_replacement(rep.range, &rep.text, rep.selection.end);
            }
            viz_draft_markdown::TabOutcome::Consumed => {}
            viz_draft_markdown::TabOutcome::Unhandled => self.refresh_completion(),
        }
    }

    fn editor_backtab(&mut self) {
        let cursor = self.editor.cursor();
        let outline = self.editor_outline();
        match outline.tab_edit(
            self.editor.text(),
            cursor..cursor,
            viz_draft_markdown::IndentDirection::Outdent,
        ) {
            viz_draft_markdown::TabOutcome::Replace(rep) => {
                self.editor
                    .apply_replacement(rep.range, &rep.text, rep.selection.end);
            }
            viz_draft_markdown::TabOutcome::Consumed
            | viz_draft_markdown::TabOutcome::Unhandled => options::cycle_thinking(self),
        }
    }

    fn completion_key(&mut self, key: KeyEvent) -> bool {
        let Some(completion) = &mut self.completion else {
            return false;
        };
        let model = completion.trigger == Trigger::Model;
        if key.code == KeyCode::Up {
            completion.up();
        } else if key.code == KeyCode::Down {
            completion.down();
        } else if key.code == KeyCode::Left && model {
            if !completion.cycle_thinking(-1) {
                return false;
            }
        } else if key.code == KeyCode::Right && model {
            if !completion.cycle_thinking(1) {
                return false;
            }
        } else if key.code == KeyCode::Esc {
            self.completion = None;
        } else if key.code == KeyCode::Tab {
            self.accept_completion(false);
        } else if key.code == KeyCode::Enter && key.modifiers.is_empty() {
            self.accept_completion(true);
        } else {
            return false;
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
        let range = completion.range;
        let effective_thinking = item.effective_thinking(completion.thinking);
        let thinking_levels = item.thinking_levels;
        match item.action {
            CompletionAction::Command(candidate) => {
                if submit && !candidate.takes_args() {
                    self.editor.set_text(format!("/{}", item.label));
                    self.submit();
                } else {
                    self.editor.set_text(format!("/{} ", item.label));
                }
            }
            CompletionAction::Mention {
                target,
                label,
                directory,
            } => {
                self.editor
                    .replace_with_reference(range, &label, target, !directory);
                if directory {
                    self.refresh_completion();
                }
            }
            CompletionAction::Model {
                harness_id,
                model_value,
                model_label,
            } => {
                let thinking = effective_thinking.and_then(|index| thinking_levels.get(index));
                let text = thinking.map_or_else(
                    || model_label.clone(),
                    |level| format!("{model_label} · {}", level.label),
                );
                let target = PromptRef::Model {
                    harness: Some(harness_id),
                    model: model_value,
                    thinking: thinking.map(|level| level.value.clone()),
                };
                self.editor
                    .replace_with_reference(range, &text, target, true);
            }
        }
    }

    fn commands(&self) -> &[viz_client::protocol::SlashCommand] {
        self.state
            .as_ref()
            .map(|state| state.commands.as_slice())
            .or_else(|| self.harness().map(|harness| harness.commands.as_slice()))
            .unwrap_or_default()
    }

    fn refresh_completion(&mut self) {
        let Some(token) = self.editor.completion_token() else {
            self.completion = None;
            return;
        };
        let trigger = token.trigger;
        let range = token.range;
        let query = token.query.to_owned();
        if trigger != Trigger::Slash
            && self
                .editor_outline()
                .in_code(self.editor.text(), self.editor.cursor())
        {
            self.completion = None;
            return;
        }
        match trigger {
            Trigger::Slash => self.refresh_slash_completion(&query, range),
            Trigger::Skill => {
                let items = completion::match_skills(&query, self.commands());
                self.completion = Completion::new(Trigger::Skill, range, items);
            }
            Trigger::Model => {
                let active_harness = self.harness().map(|harness| harness.id.as_str());
                let active_options = options::options(self);
                let active_model =
                    completion::active_model_value(&active_options, self.settings.model.as_deref());
                let items = completion::match_models(
                    &query,
                    &self.harnesses,
                    active_harness,
                    &active_options,
                    active_model,
                );
                self.completion = Completion::new(Trigger::Model, range, items);
            }
            Trigger::Thread => {
                let items = completion::match_threads(&query, self.workspace.as_ref(), self.thread);
                self.completion = Completion::new(Trigger::Thread, range, items);
            }
            Trigger::File => {
                self.files_generation += 1;
                let generation = self.files_generation;
                if let Some(root) = self.file_root() {
                    self.fetch_files(root, query, generation);
                } else {
                    self.completion = None;
                }
            }
        }
    }

    fn refresh_slash_completion(&mut self, query: &str, range: std::ops::Range<usize>) {
        let items = completion::match_commands(query, self.commands());
        let selected = self
            .completion
            .as_ref()
            .filter(|completion| completion.trigger == Trigger::Slash)
            .map_or(0, |completion| completion.selected);
        self.completion = Completion::new(Trigger::Slash, range, items).map(|mut completion| {
            completion.selected = selected.min(completion.items.len().saturating_sub(1));
            completion
        });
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

    pub fn edited(&mut self, text: String) {
        self.editor.apply_external_edit(text);
        self.refresh_completion();
        draft::track_draft(self);
    }

    pub fn submit_text(&mut self, text: &str) {
        self.editor.set_text(text);
        self.submit();
    }

    fn submit(&mut self) {
        if self.editor.text().trim().is_empty() && self.attachments.is_empty() {
            return;
        }
        if let Some((command, args)) = commands::parse(self.editor.text().trim()) {
            let args = args.to_owned();
            let text = self.editor.submit();
            crate::history::append(&text);
            self.completion = None;
            command::run(self, command, &args);
            return;
        }
        if self.launching {
            self.flash("Starting the thread…");
            return;
        }
        let draft = self.editor.submit_draft();
        let submitted = draft.clone();
        if !draft.text.trim().is_empty() {
            crate::history::append(&draft.text);
        }
        self.completion = None;
        let attachments = std::mem::take(&mut self.attachments);
        let (prompt, pending_display) = Self::prompt(&draft, &attachments);
        let (submission, fingerprint) = self.submission(prompt, pending_display);
        let id = submission_id(&mut self.retry, fingerprint);
        self.submissions.insert(
            id.clone(),
            Submitted {
                thread: self.thread,
                draft: submitted,
                attachments: attachments.clone(),
                fingerprint,
            },
        );
        self.fetch("submit", move |client| async move {
            let outcome = submission.submit(&client, id.clone(), &attachments).await;
            Ok(Update::Submitted { id, outcome })
        });
        if self.thread.is_some() {
            draft::flush_draft(self);
        }
    }

    fn submission(
        &mut self,
        prompt: viz_client::protocol::Prompt,
        pending_display: String,
    ) -> (Submission, [u8; 32]) {
        let environment = self.ctx.environment.clone();
        if let Some(thread) = self.thread {
            if !self.working() {
                self.pending_prompt = Some(pending_display);
            }
            let input = SendInput {
                thread,
                prompt: Some(prompt),
                request_id: None,
            };
            let fingerprint = fingerprint(&environment, &input);
            return (Submission::Send(input), fingerprint);
        }
        let launch = self.settings.launch(Some(prompt));
        let fingerprint = fingerprint(&environment, &(&launch, self.settings.register));
        self.launching = true;
        self.pending_prompt = Some(pending_display);
        let submission = Submission::Launch {
            launch: Box::new(launch),
            register: self.settings.register,
        };
        (submission, fingerprint)
    }

    fn prompt(
        draft: &DraftData,
        attachments: &[DraftAttachment],
    ) -> (viz_client::protocol::Prompt, String) {
        let mut prompt = encode(draft);
        for attachment in attachments {
            prompt.append_attachment(PromptAttachment {
                id: attachment.id.to_string(),
                name: attachment.name.clone(),
                mime: attachment.mime.clone(),
            });
        }
        let display = if draft.text.trim().is_empty() && !attachments.is_empty() {
            attachments
                .iter()
                .map(|attachment| format!("📎 {}", attachment.name))
                .collect::<Vec<_>>()
                .join("  ")
        } else {
            draft.text.clone()
        };
        (prompt, display)
    }

    fn on_submitted(&mut self, id: IdempotencyKey, outcome: SubmissionOutcome) {
        let Some(submitted) = self.submissions.remove(&id) else {
            return;
        };
        if submitted.thread.is_none() {
            self.launching = false;
        }
        let action = if submitted.thread.is_some() {
            "send"
        } else {
            "start the thread"
        };
        match outcome {
            SubmissionOutcome::Created(Launched { thread, .. }) => {
                self.retry = None;
                self.settings.register = false;
                draft::clear_launch_draft(self);
                self.thread = Some(thread);
                self.state = None;
                self.watch_thread(thread);
            }
            SubmissionOutcome::Sent(_) => {
                if self.retry.as_ref().is_some_and(|(retry, _)| *retry == id) {
                    self.retry = None;
                }
            }
            SubmissionOutcome::Rejected(error) => {
                self.restore_submission(submitted, None);
                self.say(Line::styled(
                    format!("✗ Couldn’t {action}: {error}"),
                    theme::error(),
                ));
            }
            SubmissionOutcome::Unknown => {
                self.restore_submission(submitted, Some(id));
                self.say(Line::styled(
                    format!(
                        "✗ Couldn’t confirm the server got it, so it’s back in the editor. \
                         Submit it unchanged to {action}; it won’t run twice."
                    ),
                    theme::error(),
                ));
            }
        }
    }

    fn restore_submission(&mut self, submitted: Submitted, retry: Option<IdempotencyKey>) {
        self.pending_prompt = None;
        if self.thread != submitted.thread
            || !self.editor.is_empty()
            || !self.attachments.is_empty()
        {
            return;
        }
        self.editor.set_draft(submitted.draft);
        self.attachments = submitted.attachments;
        self.retry = retry.map(|id| (id, submitted.fingerprint));
    }

    fn stop(&mut self) {
        if let Some(thread) = self.thread {
            self.done_request(
                "interrupt",
                StopThread {
                    thread,
                    scope: StopScope::Turn,
                    request_id: None,
                },
            );
            self.flash("Interrupting…");
        }
    }

    pub fn switch_to(&mut self, thread: ThreadId, title: Option<String>) {
        // The view can outlive a failed watch; reopen it when the subscription
        // is gone instead of treating the thread as already open.
        if self.thread == Some(thread) && self.watch == Some(thread) {
            return;
        }
        draft::leave_draft(self);
        self.thread = Some(thread);
        self.state = None;
        self.answering = None;
        self.run_started = None;
        self.cost = None;
        self.last_answer = None;
        self.pending_prompt = None;
        self.git = None;
        self.transcript.reset();
        self.screen = Screen::Reset;
        let title = title
            .or_else(|| self.summary().map(|summary| summary.title.clone()))
            .unwrap_or_else(|| thread.short());
        self.say(Line::styled(format!("── {title} ──"), theme::dim()));
        self.watch_thread(thread);
    }
}
