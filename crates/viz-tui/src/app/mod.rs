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
    Change, Client, Error, LiveConnection, SessionEvent, SessionHandle, Submission,
    SubmissionOutcome,
    catalog::{CatalogEffect, Choices, Reply, Request},
    content,
    core::{
        Core, Effect, GitEffect, Msg,
        directory::{DirectoryEffect, Request as DirectoryRequest},
    },
    draft::{DraftAttachment, DraftData, DraftEffect, DraftMsg, DraftTasks, encode},
    fingerprint, placement,
    protocol::{
        EntryAnchor, EntryData, EntryId, EntryPage, Environment, FileSearchMatch, FormValue,
        GitDiff, GitStatus, Harness, HarnessRequestId, IdempotencyKey, Launched, ListEnvironments,
        OptionValue, PromptRef, RemoveWorktree, RequestBodyView, RunRequest, SearchThreads,
        SendInput, StopScope, ThreadChange, ThreadId, ThreadState, ThreadStatus, ThreadSummary,
        UsageCost, Worktree, WorktreeTarget, limits,
    },
    session::WatchRequest,
    submission_id,
    thread::{Committed, Hydration, Paging, Read},
};
use viz_transcript::present;

pub mod agents;
pub mod command;

pub mod options;
pub mod requests;

use options::ResumeView;

pub use self::{
    agents::{Agent, Standing},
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
    transcript::Transcript,
};

pub const THREADS: &str = "Threads";
const QUIT_WINDOW: Duration = Duration::from_secs(1);
pub const FILE_LIMIT: u16 = 12;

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
    History {
        read: Read<EntryAnchor>,
        page: viz_client::Result<EntryPage>,
    },
    Diff {
        thread: ThreadId,
        diff: GitDiff,
    },
    Catalog(Box<Reply>),
    Environments(Vec<Environment>),
    Action(Box<Msg>),
    Directory(Box<viz_client::core::directory::Reply>),
    Hydrated {
        read: Hydration,
        data: Option<(u64, Box<EntryData>)>,
    },
    WorktreeRemoved {
        path: String,
    },
    WorktreeDirty {
        path: String,
    },
    Failed {
        action: &'static str,
        error: String,
    },
}

pub type Pick = Picker<Choice>;

#[derive(Debug, Clone)]
pub enum Choice {
    Thread(ThreadId),
    /// A thread another environment owns.
    PeerThread {
        environment: String,
        thread: ThreadId,
    },
    Option {
        id: String,
        value: OptionValue,
    },
    Setting(String),
    HarnessModel {
        harness: String,
        model: Option<String>,
        model_name: Option<String>,
    },
    Worktree(WorktreeTarget),
    PickBranch,
    PickRemoveWorktree(Vec<Worktree>),
    RemoveWorktree {
        path: String,
        force: bool,
    },
    Environment(String),
    Detach(Option<usize>),
    Delete(ThreadId),
    ChildThread(ThreadId),
    CancelAction(viz_client::action::Action),
    Cancel,
}

#[derive(Debug)]
pub struct Answering {
    pub request: HarnessRequestId,
    pub selected: usize,
    pub field: usize,
    pub chosen: Vec<String>,
    pub submitted: Option<String>,
    pub values: BTreeMap<String, FormValue>,
    pub error: Option<String>,
}

/// Submission attempts parked per environment.
#[derive(Debug, Default)]
pub struct Submissions {
    submissions: HashMap<IdempotencyKey, Submitted>,
    retry: Option<(IdempotencyKey, [u8; 32])>,
}

pub struct App {
    /// Runtime handles for debounce effects.
    pub timers: DraftTasks,
    /// Deliver draft completions independently of session updates.
    pub draft_tx: mpsc::UnboundedSender<DraftMsg>,
    /// Draft messages consumed by the terminal loop.
    pub draft_rx: mpsc::UnboundedReceiver<DraftMsg>,
    pub cwd: PathBuf,
    pub core: Core,
    pub settings: Settings,
    /// Explicit choices that win over draft values.
    pub overrides: placement::LaunchOverrides,
    pub state: Option<ThreadState>,
    pub transcript: Transcript,
    pub editor: Editor,
    pub pick: Option<Pick>,
    pub waiting: Waiting,
    pub completion: Option<Completion>,
    pub answering: Option<Answering>,
    pub options: render::Options,
    pub attachments: Vec<DraftAttachment>,
    pub resume_view: ResumeView,
    pub model_tab: usize,
    pub git: Option<GitStatus>,
    /// Keep rendering data for the live predecessor while the new pane loads.
    pub previous: Option<(ThreadState, Transcript)>,

    pub screen: Screen,
    pub control: Vec<String>,
    pub launching: bool,
    pub pending_prompt: Option<String>,
    pub quit_armed: Option<Instant>,
    pub focused: bool,
    pub run_started: Option<Instant>,
    pub frame: usize,
    pub last_answer: Option<String>,
    pub cost: Option<UsageCost>,
    pub notice: Option<(String, Instant)>,
    pub title_shown: Option<String>,
    pub editor_width: u16,
    pub draft: Submissions,
    pub handle: SessionHandle,
    pub parked: HashMap<String, Submissions>,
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
    Requested,
    Flushing,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Waiting {
    #[default]
    None,
    Environments,
}

impl App {
    pub fn new(
        cwd: PathBuf,
        settings: Settings,
        handle: SessionHandle,
        updates: mpsc::UnboundedSender<(viz_client::SessionId, Update)>,
    ) -> Self {
        let (draft_tx, draft_rx) = mpsc::unbounded_channel();
        Self {
            draft_tx,
            draft_rx,
            cwd,
            core: Core::default(),
            overrides: placement::LaunchOverrides(settings.clone()),
            settings,
            state: None,
            transcript: Transcript::default(),
            editor: Editor::default(),
            pick: None,
            waiting: Waiting::None,
            completion: None,
            answering: None,

            options: render::Options {
                thinking: false,
                tools: false,
            },
            attachments: Vec::new(),
            resume_view: ResumeView::Project,
            model_tab: 0,
            git: None,
            previous: None,

            screen: Screen::Keep,
            control: Vec::new(),
            launching: false,
            pending_prompt: None,
            quit_armed: None,
            focused: true,
            run_started: None,
            frame: 0,
            last_answer: None,
            cost: None,
            notice: None,
            title_shown: None,
            editor_width: 80,
            draft: Submissions::default(),
            timers: DraftTasks::default(),
            handle,
            parked: HashMap::new(),
            updates,
            quit: Quit::Running,
        }
    }

    pub fn environment(&self) -> &str {
        self.core
            .environment()
            .expect("the TUI starts after the handshake")
    }

    pub fn animating(&self) -> bool {
        self.working()
            || self.launching
            || self.core.failure().is_some()
            || agents::active_agents(self) > 0
    }

    pub fn working(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|state| state.status == ThreadStatus::Working)
    }

    pub fn summary(&self) -> Option<&ThreadSummary> {
        let thread = self.core.thread()?;
        self.core.workspace().summary(thread)
    }

    pub fn title(&self) -> Option<&str> {
        self.summary()
            .map(|summary| summary.title.as_str())
            .or(self.settings.title.as_deref())
    }

    pub fn request(&self) -> Option<&RunRequest> {
        self.core
            .questions()
            .pending()
            .next()
            .filter(|request| Some(request.thread) == self.core.thread())
    }

    pub const fn request_loading(&self) -> bool {
        self.core.questions().loading()
    }

    pub fn harness(&self) -> Option<&Harness> {
        if let Some(state) = &self.state {
            return self
                .core
                .catalog()
                .harnesses()
                .iter()
                .find(|harness| harness.id == state.harness);
        }
        self.settings
            .launch_harness(self.core.catalog().harnesses())
    }

    pub fn resume_latest(&mut self) {
        if let Some(thread) = placement::latest(
            self.core.workspace().threads(),
            self.settings.project.as_deref(),
        ) {
            self.navigate(Msg::Open(thread));
            return;
        }
        self.say(Line::styled(
            "No earlier thread here; starting a new one",
            theme::dim(),
        ));
    }

    fn on_change(&mut self, change: Change, ingested: Committed) {
        match change {
            Change::ThreadSnapshot { state, .. } => {
                self.previous = None;
                let state = *state;
                self.set_state(state.state);
                self.apply_ingested(ingested);
            }
            Change::Thread { change, .. } if self.core.pending().is_some() => {
                if let Some((state, _)) = &mut self.previous {
                    match change {
                        ThreadChange::State(next) => *state = *next,
                        ThreadChange::Live(delta) => {
                            self.core.transcript_mut().apply_live_delta(delta);
                        }
                        ThreadChange::Upsert(_) | ThreadChange::Notice(_) | ThreadChange::Reset => {
                        }
                    }
                }
            }
            Change::Thread { change, .. } => match change {
                ThreadChange::Upsert(_) => self.apply_ingested(ingested),
                ThreadChange::State(state) => self.set_state(*state),
                ThreadChange::Live(delta) => self.core.transcript_mut().apply_live_delta(delta),
                ThreadChange::Notice(notice) => self.on_notice(&notice),
                ThreadChange::Reset => {}
            },
            Change::Workspace { .. } | Change::Harnesses | Change::Git { .. } => {}
        }
    }

    fn on_notice(&mut self, notice: &viz_client::protocol::SessionNotice) {
        let prefix = match notice.severity {
            viz_client::protocol::NoticeSeverity::Info => "",
            viz_client::protocol::NoticeSeverity::Warning => "Warning: ",
            viz_client::protocol::NoticeSeverity::Error => "Error: ",
        };
        let text = match &notice.description {
            Some(description) if !description.is_empty() => {
                format!("{prefix}{}: {description}", notice.title)
            }
            _ => format!("{prefix}{}", notice.title),
        };
        self.flash(text);
    }

    pub fn session_event(&mut self, event: SessionEvent) {
        self.update_core(Msg::Session(Box::new(event)));
    }

    pub fn navigate(&mut self, msg: Msg) {
        self.update_core(msg);
    }

    pub fn update_core(&mut self, msg: Msg) {
        let old = self.core.thread();
        let home = matches!(msg, Msg::Home);
        let previous = self.core.environment().map(str::to_owned);
        let effects = self.core.update(msg);
        if let Some(name) = previous
            && let Some(next) = self.core.environment()
            && name != next
        {
            let draft = self.parked.remove(next).unwrap_or_default();
            self.reset_view();
            self.parked
                .insert(name, std::mem::replace(&mut self.draft, draft));
        } else if home || self.core.thread() != old {
            self.reset_view();
        }
        if self.core.thread() != old && self.core.thread().is_some() {
            self.draft_msg(DraftMsg::Present);
        }
        for effect in effects {
            self.apply_effect(effect);
        }
    }

    pub fn apply_effect(&mut self, effect: Effect) {
        match effect {
            Effect::Connected => self.connected(),
            Effect::Watched(change, committed) => self.on_change(change, committed),
            Effect::Action(effect) => self.on_action(effect),
            Effect::Directory { .. } => self.resume_draft(),
            Effect::Draft(effect) => self.on_draft(effect),
            Effect::Catalog(effect) => self.on_catalog(effect),
            Effect::Watch(thread) => {
                let id = self.handle.watch_thread(thread);
                self.update_core(Msg::Issued(WatchRequest::new(id, thread)));
                let title = self
                    .summary()
                    .map_or_else(|| thread.short(), |summary| summary.title.clone());
                self.say(Line::styled(format!("── {title} ──"), theme::dim()));
            }
            Effect::Switch(environment, thread) => {
                self.disconnected();
                self.git = None;
                self.settings = Settings::default();
                self.overrides = placement::LaunchOverrides::default();
                self.pick = None;
                self.editor.clear_references();
                self.say(Line::styled(
                    format!("── environment: {environment} ──"),
                    theme::dim(),
                ));
                if let Some(request) = self.handle.switch_environment(environment, thread) {
                    self.update_core(Msg::Issued(request));
                }
            }
            Effect::Unwatch => self.handle.unwatch_thread(),
            Effect::DirectoryJob(effect) => self.on_directory_job(effect),
            Effect::WatchThreadFailed(error) => {
                if self.core.live().is_some()
                    && let Some((state, transcript)) = self.previous.take()
                {
                    self.transcript = transcript;
                    self.set_state(state);
                    self.load_rows();
                }
                self.on_failed("open the thread", &viz_client::report(&error));
            }
            Effect::Git(git) => self.on_git(git),
            Effect::Lost {
                was_connected: true,
                ..
            }
            | Effect::Fatal(_) => self.disconnected(),
            Effect::Endpoint
            | Effect::Finished(_)
            | Effect::Lost {
                was_connected: false,
                ..
            } => {}
        }
    }

    fn on_git(&mut self, effect: GitEffect) {
        match effect {
            GitEffect::Watch(thread) => {
                self.git = None;
                let request = self.handle.watch_git(thread);
                self.update_core(Msg::GitIssued(request));
            }
            GitEffect::Unwatch => {
                self.git = None;
                self.handle.unwatch_git();
            }
            GitEffect::Status(status) => {
                self.git = match status {
                    viz_client::protocol::GitObservation::Status(status) => Some(status),
                    viz_client::protocol::GitObservation::Stopped => None,
                    viz_client::protocol::GitObservation::Failed(error) => {
                        self.on_failed("read Git status", &error);
                        None
                    }
                };
            }
            GitEffect::Failed(error) => {
                self.on_failed("watch the checkout", &viz_client::report(&error));
            }
        }
    }

    fn disconnected(&mut self) {
        self.pending_prompt = None;
        self.previous = None;
        self.launching = false;
        for (id, submitted) in std::mem::take(&mut self.draft.submissions) {
            self.restore_submission(submitted, Some(id));
        }
    }

    pub fn resolve_project(&mut self) {
        (self.settings.project, self.settings.register) = placement::resolve(
            self.core.workspace().projects(),
            &self.cwd,
            self.settings.project.as_deref(),
            self.core.same_host(),
        );
    }

    fn connected(&mut self) {
        if self.core.thread().is_none() && self.settings.project.is_none() {
            self.resolve_project();
        }
        self.resume_draft();
        self.draft_msg(DraftMsg::Present);
        if self
            .pick
            .as_ref()
            .is_some_and(|picker| picker.mode == TabMode::Threads)
        {
            options::open_threads(self);
        }
        self.fetch_levels();
        self.environments_ready();
    }

    pub fn on_update(&mut self, session: viz_client::SessionId, update: Update) {
        if !self.core.is_current(session) {
            return;
        }

        match update {
            Update::Submitted { id, outcome } => self.on_submitted(id, outcome),
            Update::History { read, page } => {
                match self.core.reads().page(read, page, Paging::Scrollback) {
                    Some(Ok(_)) => self.load_rows(),
                    Some(Err(error)) => {
                        self.on_failed("load earlier history", &viz_client::report(&error));
                    }
                    None => {}
                }
            }
            Update::Diff { thread, diff } => self.on_diff(thread, &diff),
            Update::Catalog(reply) => {
                self.update_core(Msg::CatalogReply(reply, options::registered_project(self)));
            }
            Update::Environments(environments) => {
                self.core.refresh_environments(environments);
                self.environments_ready();
            }
            Update::Action(msg) => {
                self.update_core(*msg);
                self.open_pending();
            }
            Update::Directory(reply) => self.update_core(Msg::DirectoryReply(
                reply,
                options::registered_project(self),
            )),
            Update::Hydrated { read, data } => {
                let data = data.map(|(rev, data)| (rev, *data));
                let outcome = self.core.reads().finish_entry(read, None, data);
                if let Some(answer) = outcome.and_then(|facts| facts.last_answer) {
                    self.last_answer = Some(answer);
                }
            }
            Update::WorktreeDirty { path } => options::confirm_force_remove_worktree(self, path),

            Update::WorktreeRemoved { path } => {
                self.say(Line::styled(
                    format!("Removed worktree {path}"),
                    theme::dim(),
                ));
            }

            Update::Failed { action, error } => self.on_failed(action, &error),
        }
    }

    fn on_diff(&mut self, thread: ThreadId, diff: &GitDiff) {
        if self.core.thread() == Some(thread) {
            command::show_patches(self, diff);
        }
    }

    fn fetch_levels(&mut self) {
        if self.core.thread().is_none()
            && let Some(request) = self.core.catalog().levels(&self.settings)
        {
            self.update_core(Msg::Catalog(request));
        }
    }

    fn on_action(&mut self, effect: viz_client::action::ActionEffect) {
        use viz_client::action::ActionEffect;
        match effect {
            ActionEffect::Run(job) => {
                if self.live().is_some() {
                    self.fetch("perform action", move |client| async move {
                        Ok(Update::Action(Box::new(job.run(client).await)))
                    });
                } else {
                    self.update_core(job.offline());
                }
            }
            ActionEffect::Answered(_) => {}
            ActionEffect::Failed(action, error) => {
                self.on_failed(action, &viz_client::report(&error));
            }
            ActionEffect::Rejected(id, answer) => {
                if let Some(form) = self.answering.as_mut().filter(|form| form.request == id)
                    && let viz_client::protocol::RequestAnswer::Accept { fields } = answer
                {
                    form.values = fields;
                    if let Some(text) = form.submitted.take() {
                        self.editor.set_text(text);
                    }
                }
            }
        }
    }

    fn on_catalog(&mut self, effect: CatalogEffect) {
        match effect {
            CatalogEffect::Run(job) => self.fetch("load options", move |client| async move {
                Ok(Update::Catalog(Box::new(job.run(client).await)))
            }),
            CatalogEffect::Listed => self.fetch_levels(),
            CatalogEffect::Choices(_, Choices::Worktrees, _, trees) => {
                options::pick_worktree(self, &trees);
            }
            CatalogEffect::Choices(_, _, Some(page), _) => {
                options::pick_branches(self, page.branches, page.default.as_deref());
            }
            CatalogEffect::Choices(..) => {}
            CatalogEffect::Failed(request, error) => self.on_failed(
                match request {
                    Request::Move(..) => "move the thread",
                    Request::Configure(..) => "change the option",
                    Request::List | Request::Levels(_) => "load harness options",
                    Request::Choices(..) => "list checkouts",
                },
                &error,
            ),
        }
    }

    fn environments_ready(&mut self) {
        let open = self.waiting == Waiting::Environments;
        self.waiting = Waiting::None;
        if open {
            options::open_environments(self);
        }
    }

    fn on_directory_job(&mut self, effect: DirectoryEffect) {
        match effect {
            DirectoryEffect::Run(job) => {
                if self.live().is_none() {
                    self.update_core(Msg::DirectoryReply(
                        Box::new(job.offline()),
                        options::registered_project(self),
                    ));
                } else {
                    self.fetch("update workspace", move |client| async move {
                        Ok(Update::Directory(Box::new(job.run(client).await)))
                    });
                }
            }
            DirectoryEffect::Hits(query, hits) => options::pick_search(self, &query, hits),
            DirectoryEffect::Files(_, files) => self.on_files(files),
            DirectoryEffect::Triaged(params, _) => {
                use viz_client::protocol::TriageAction;
                match params.action {
                    TriageAction::Settle => self.flash("Marked done"),
                    TriageAction::Archive => self.flash("Archived"),
                    TriageAction::Reopen
                    | TriageAction::Unarchive
                    | TriageAction::MarkUnread
                    | TriageAction::MarkRead
                    | TriageAction::Restore { .. } => {}
                }
            }
            DirectoryEffect::Kept { path, error } => self.on_failed(
                "remove the deleted thread's worktree",
                &format!("{path}: {error}"),
            ),
            DirectoryEffect::Failed(request, error) => self.on_failed(
                match request {
                    DirectoryRequest::Search(_) => "search",
                    DirectoryRequest::Files(_) => "search files",
                    DirectoryRequest::Delete(_) => "delete the thread",
                    DirectoryRequest::Update(_) | DirectoryRequest::Triage(..) => {
                        "update the thread"
                    }
                },
                &viz_client::report(&error),
            ),
        }
    }

    fn on_files(&mut self, files: Vec<FileSearchMatch>) {
        if let Some(token) = self.editor.completion_token()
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
        let Some(request) = self.request() else {
            self.answering = None;
            return;
        };
        let id = request.id;
        let Some(body) = request.body.inline() else {
            self.answering = None;
            return;
        };

        if self.answering.as_ref().map(|answering| answering.request) != Some(id) {
            let message = body.message().to_owned();
            self.answering = Some(Answering {
                request: id,
                selected: 0,
                field: 0,
                chosen: Vec::new(),
                submitted: None,
                values: BTreeMap::new(),
                error: None,
            });
            self.notify(&message);
        }
    }

    fn apply_ingested(&mut self, ingested: Committed) {
        if ingested.prompt_committed {
            self.pending_prompt = None;
        }
        if let Some(answer) = ingested.last_answer {
            self.last_answer = Some(answer);
        }
        if let Some(cost) = ingested.cost {
            self.cost = Some(cost);
        }
        self.load_rows();
    }

    fn load_rows(&mut self) {
        if let Some(thread) = self.core.thread() {
            if let Some(before) = self.core.transcript().before {
                self.load_history(thread, before);
            }
            for entry in self.core.partials() {
                self.hydrate(thread, entry);
            }
        }
    }

    pub fn say(&mut self, line: Line<'static>) {
        self.transcript
            .push_note(crate::transcript::visible(&self.core), vec![line]);
    }

    pub fn say_lines(&mut self, lines: Vec<Line<'static>>) {
        self.transcript
            .push_note(crate::transcript::visible(&self.core), lines);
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
            .filter(|live| self.core.is_current(live.session))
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

    /// Feed an editor or timer event to Core.
    pub fn draft_msg(&mut self, msg: DraftMsg) {
        self.update_core(Msg::Draft(Box::new(msg)));
    }

    fn resume_draft(&mut self) {
        if self.core.target() == viz_client::core::Target::Home {
            self.draft_msg(DraftMsg::Resume {
                project: self.settings.project.clone(),
                fresh: viz_client::protocol::DraftId::new(),
                overrides: Box::new(self.overrides.clone()),
            });
        }
    }

    /// Snapshot the editor after a local change.
    pub fn track_draft(&mut self) {
        if self.launching {
            return;
        }
        self.resume_draft();
        let mut data = self.editor.draft();
        data.attachments.clone_from(&self.attachments);
        self.draft_msg(DraftMsg::Edit(viz_client::draft::Edit {
            data,
            launch: self
                .core
                .thread()
                .is_none()
                .then(|| Box::new(self.settings.draft())),
            now: viz_client::time::now_ms(),
            surface: viz_client::commands::Surface::TuiSlash,
        }));
    }

    fn on_draft(&mut self, effect: DraftEffect) {
        match effect {
            DraftEffect::Show(mut data) => {
                self.attachments = std::mem::take(&mut data.attachments);
                self.editor.set_draft(data);
                self.completion = None;
            }
            DraftEffect::Launch(settings) => {
                self.settings = Settings {
                    title: self.settings.title.take(),
                    register: self.settings.register,
                    ..*settings
                };
                self.fetch_levels();
            }
            DraftEffect::Exit => self.quit = Quit::Exit,
            DraftEffect::Failed(error) => {
                self.quit = Quit::Running;
                self.on_failed("sync draft", &error);
            }
            task @ (DraftEffect::Run(_)
            | DraftEffect::Schedule { .. }
            | DraftEffect::Cancel(..)) => {
                let updates = self.draft_tx.clone();
                self.timers
                    .perform(task, &self.handle, &self.core, move |msg| {
                        if updates.send(msg).is_err() {
                            tracing::debug!("the TUI event loop has ended");
                        }
                    });
            }
        }
    }

    fn load_history(&mut self, thread: ThreadId, before: EntryId) {
        let anchor = EntryAnchor::Before { entry: before };
        let Some(read) = self.core.reads().request_page(thread, anchor) else {
            return;
        };
        self.fetch("load earlier history", move |client| async move {
            let page = read.fetch(client, Some(limits::MAX_PAGE_LIMIT)).await;
            Ok(Update::History { read, page })
        });
    }

    fn hydrate(&mut self, thread: ThreadId, entry: EntryId) {
        let Some(read) = self.core.reads().request_entry(thread, entry, None) else {
            return;
        };
        self.fetch("fetch the full entry", move |client| async move {
            let limit = usize::try_from(limits::AUTO_HYDRATE_ENTRY_BYTES).unwrap_or(usize::MAX);
            let data = match content::entry_revisioned(&client, thread, entry, limit).await {
                Ok((rev, data)) => Some((rev, Box::new(data))),
                Err(error) => {
                    tracing::debug!(%error,"couldn't fetch a full entry");
                    None
                }
            };
            Ok(Update::Hydrated { read, data })
        });
    }

    fn search_threads(&mut self, query: String) {
        self.update_core(Msg::Directory(DirectoryRequest::Search(SearchThreads {
            query,
            limit: Some(50),
        })));
    }

    fn fetch_environments(&mut self) {
        self.fetch("list environments", |client| async move {
            let list = client.request(&ListEnvironments {}).await?;
            Ok(Update::Environments(list.environments))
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

    fn reset_view(&mut self) {
        self.editor.set_text("");
        self.attachments.clear();
        self.completion = None;
        self.answering = None;

        self.run_started = None;
        self.cost = None;
        self.last_answer = None;
        self.pending_prompt = None;
        if self.core.live().is_none() {
            self.previous = None;
        }
        if let Some(state) = self.state.take()
            && self.core.live().is_some()
        {
            self.previous = Some((state, std::mem::take(&mut self.transcript)));
        }
        self.transcript.reset();
        self.screen = Screen::Reset;
    }

    pub fn remaining_attachment_bytes(&self) -> usize {
        let used: usize = self.attachments.iter().map(|att| att.bytes().len()).sum();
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
            .map(|word| attachments::resolve_path(word, &self.cwd))
            .collect();
        self.attach_files(&paths);
    }

    pub fn attach_files(&mut self, paths: &[PathBuf]) {
        let (loaded, errors) = attachments::load_files(paths, self.remaining_attachment_bytes());
        self.add_attachments(loaded, errors);
    }

    fn add_attachments(&mut self, loaded: Vec<DraftAttachment>, errors: Vec<String>) {
        let caps = self.state.as_ref().map(|state| state.attachments);
        let mut added = Vec::new();
        for att in loaded {
            if let Some(caps) = caps
                && let Some(reason) =
                    viz_client::attachments::unsupported_media_reason(caps, &att.mime)
            {
                self.flash(format!("{}: {reason}", att.name));
                continue;
            }
            added.push(format!(
                "{} ({})",
                att.name,
                present::format_bytes(att.bytes().len() as u64)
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
        if let Some(paths) = attachments::parse_pasted_paths(text, &self.cwd) {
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
        self.core.cancel_search();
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
            self.update_core(Msg::Action(viz_client::action::Action::Retry));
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
            self.quit = Quit::Requested;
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
        if key.code == KeyCode::Up {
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
                    self.quit = Quit::Requested;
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
        self.core.cancel_files();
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
            Trigger::Model => {
                let active_harness = self.harness().map(|harness| harness.id.as_str());
                let active_options = options::options(self);
                let active_model =
                    completion::active_model_value(&active_options, self.settings.model.as_deref());
                let items = completion::match_models(
                    &query,
                    self.core.catalog().harnesses(),
                    active_harness,
                    &active_options,
                    active_model,
                );
                self.completion = Completion::new(Trigger::Model, range, items);
            }
            Trigger::Thread => {
                let items =
                    completion::match_threads(&query, self.core.workspace(), self.core.thread());
                self.completion = Completion::new(Trigger::Thread, range, items);
            }
            Trigger::File => {
                if let Some(root) = self.core.file_root(options::registered_project(self)) {
                    self.update_core(Msg::Directory(DirectoryRequest::Files(
                        viz_client::protocol::SearchFiles {
                            root,
                            query,
                            limit: Some(FILE_LIMIT),
                        },
                    )));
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

    pub fn edited(&mut self, text: String) {
        self.editor.apply_external_edit(text);
        self.refresh_completion();
        self.track_draft();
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
        if self.live().is_none() {
            self.on_failed("submit", "not connected");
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
        let id = submission_id(&mut self.draft.retry, fingerprint);
        self.draft.submissions.insert(
            id.clone(),
            Submitted {
                thread: self.core.thread(),
                draft: submitted,
                attachments: attachments.clone(),
                fingerprint,
            },
        );
        self.fetch("submit", move |client| async move {
            let outcome = submission.submit(&client, id.clone(), &attachments).await;
            Ok(Update::Submitted { id, outcome })
        });
        if self.core.thread().is_some() {
            self.track_draft();
        }
    }

    fn submission(
        &mut self,
        prompt: viz_client::protocol::Prompt,
        pending_display: String,
    ) -> (Submission, [u8; 32]) {
        let environment = self.environment().to_owned();
        if let Some(thread) = self.core.thread() {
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
            prompt.append_attachment(attachment.reference());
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
        let Some(submitted) = self.draft.submissions.remove(&id) else {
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
                self.draft.retry = None;
                self.settings.register = false;
                if let viz_client::core::Target::Launch(id) = self.core.target() {
                    self.draft_msg(DraftMsg::Discard(id));
                }
                self.update_core(Msg::Open(thread));
            }
            SubmissionOutcome::Sent(_) => {
                if self
                    .draft
                    .retry
                    .as_ref()
                    .is_some_and(|(retry, _)| *retry == id)
                {
                    self.draft.retry = None;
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
        if self.core.thread() != submitted.thread
            || !self.editor.is_empty()
            || !self.attachments.is_empty()
        {
            return;
        }
        self.editor.set_draft(submitted.draft);
        self.attachments = submitted.attachments;
        self.track_draft();
        self.draft.retry = retry.map(|id| (id, submitted.fingerprint));
    }

    fn stop(&mut self) {
        if let Some(thread) = self.core.thread() {
            self.update_core(Msg::Action(viz_client::action::Action::Stop(
                thread,
                StopScope::Turn,
            )));
            self.flash("Interrupting…");
        }
    }
}
