//! The TUI's state and its response to input and server changes.
//!
//! The app never performs I/O. It records [`Effect`]s, which the run loop
//! executes against the client and answers with [`Outcome`]s, and it keeps the
//! current thread's full transcript in memory for whole-document rendering.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use viz_client::{
    core::{
        Change, DraftAttachment, DraftData, Submission, SubmissionOutcome, codec, fingerprint,
        submission_id,
    },
    protocol::{
        AnswerRequest, CancelChild, ConfigureThread, DeleteDraft, DeleteThread, EntryData, EntryId,
        EntryPage, Environment, FileRoot, FileSearchMatch, FormValue, GitBranch, GitDiff,
        GitStatus, Harness, HarnessRequestId, HarnessSession, IdempotencyKey, ImportSession,
        Launched, MoveThread, Moved, OptionValue, PromptAttachment, PromptRef, QueuedInput,
        RemoveWorktree, RequestBody, RequestBodyView, RequestState, RunId, RunRequest, SaveDraft,
        SearchHit, SendInput, ThreadChange, ThreadId, ThreadState, ThreadStatus, ThreadSummary,
        TriageThread, UpdateThread, UsageCost, Worktree, WorktreeTarget, limits,
    },
    workspace::WorkspaceReplica,
};
use viz_transcript::present;

mod agents;
mod command;
mod draft;
mod options;
mod queue;
mod requests;

use self::options::{ImportBrowser, ResumeView};
pub use self::{
    agents::{Agent, Standing},
    requests::request_choices,
};
use super::{
    attachments::{self, ClipboardContent},
    commands,
    completion::{self, Action, Completion},
    editor::{Editor, Trigger},
    osc,
    picker::Picker,
    render, theme,
    transcript::{Ingested, Transcript},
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

pub use viz_client::placement::LaunchSettings as Settings;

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
    /// Read an image, file list, or text from the clipboard (local or OSC
    /// 5522).
    PasteClipboard,
    /// Switch the live connection to another environment.
    SwitchEnvironment(String),
    Quit,
}

/// A prompt on its way to the server.
#[derive(Debug)]
struct Submitted {
    /// The thread it was sent to; `None` for a launch.
    thread: Option<ThreadId>,
    draft: DraftData,
    attachments: Vec<DraftAttachment>,
    fingerprint: [u8; 32],
}

/// A request the run loop sends on the app's behalf.
#[derive(Debug)]
pub enum Job {
    /// Stages `attachments` and submits a prompt once under `id`.
    Submit {
        id: IdempotencyKey,
        submission: Submission,
        attachments: Vec<DraftAttachment>,
    },
    Stop(ThreadId),
    /// Takes a queued input out of the queue, back into the editor when
    /// `edit` is set.
    Unqueue {
        thread: ThreadId,
        run: RunId,
        edit: bool,
    },
    Answer(AnswerRequest),
    /// Fetches a projected question body over the content plane.
    RequestBody {
        thread: ThreadId,
        request: HarnessRequestId,
    },
    Configure(ConfigureThread),
    Retitle(UpdateThread),
    /// Lists harnesses; `generation` orders it against model probes.
    Harnesses {
        generation: u64,
    },
    /// Learns `model`'s options; `generation` orders it against lists.
    HarnessOptions {
        generation: u64,
        harness: String,
        model: String,
    },
    Environments,
    Files {
        root: FileRoot,
        query: String,
        generation: u64,
    },
    Resume(viz_client::protocol::SendInput),
    Triage(TriageThread),
    Delete(DeleteThread),
    Move(MoveThread),
    Worktrees {
        project: String,
    },
    Branches {
        project: String,
    },
    RemoveWorktree(RemoveWorktree),
    HarnessSessions {
        harness: String,
        project: Option<String>,
        cursor: Option<String>,
    },
    ImportSession(ImportSession),
    Search(String),
    CancelChild(CancelChild),
    /// Fetches the checkout's patches for `/diff`.
    Diff(ThreadId),
    SaveDraft {
        ticket: viz_client::core::Ticket,
        save: Box<SaveDraft>,
    },
    DeleteDraft {
        ticket: viz_client::core::Ticket,
        delete: DeleteDraft,
    },
    /// Fetches the page of history before `before`.
    History {
        thread: ThreadId,
        before: EntryId,
    },
    /// Fetches the full content of an entry trimmed on the control channel.
    Hydrate {
        thread: ThreadId,
        entry: EntryId,
    },
}

/// A finished [`Job`].
#[derive(Debug)]
pub enum Outcome {
    /// How the submission under `id` ended.
    Submitted {
        id: IdempotencyKey,
        outcome: SubmissionOutcome,
    },
    Imported(Launched),
    /// The server's harness list, answering the request issued as
    /// `generation`.
    Harnesses {
        generation: u64,
        harnesses: Vec<Harness>,
    },
    /// The server's entry for a probed harness, answering `generation`.
    HarnessOptions {
        generation: u64,
        harness: Harness,
    },
    Environments(Vec<Environment>),
    Files {
        generation: u64,
        files: Vec<FileSearchMatch>,
    },
    Moved(Moved),
    Unqueued {
        thread: ThreadId,
        input: QueuedInput,
        edit: bool,
    },
    Hydrated {
        thread: ThreadId,
        entry: EntryId,
        data: Result<(u64, Box<EntryData>), String>,
    },
    History {
        thread: ThreadId,
        before: EntryId,
        page: EntryPage,
    },
    Diff {
        thread: ThreadId,
        diff: GitDiff,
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
    HarnessSessions {
        harness: String,
        supported: bool,
        sessions: Vec<HarnessSession>,
        next: Option<String>,
        append: bool,
    },
    Search {
        query: String,
        hits: Vec<SearchHit>,
    },
    DraftSynced {
        draft: viz_client::protocol::DraftId,
        ticket: viz_client::core::Ticket,
        rev: u64,
    },
    DraftFailed {
        draft: viz_client::protocol::DraftId,
        ticket: viz_client::core::Ticket,
        action: &'static str,
        error: String,
    },
    RequestBody {
        thread: ThreadId,
        request: HarnessRequestId,
        body: Result<RequestBody, String>,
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
    /// A harness and optional model for new threads.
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
    ImportSession {
        harness: String,
        session: String,
        project: Option<String>,
        title: Option<String>,
        existing: Option<ThreadId>,
    },
    MoreSessions {
        harness: String,
        project: Option<String>,
        cursor: String,
    },
    Environment(String),
    /// Removes one attachment by index, or all when `None`.
    Detach(Option<usize>),
    /// Takes a queued input out of the queue, back into the editor when
    /// `edit` is set.
    Unqueue {
        run: RunId,
        edit: bool,
    },
    Delete(ThreadId),
    ChildThread(ThreadId),
    CancelChild(ThreadId),
    Cancel,
}

/// Progress through answering the first pending request.
#[derive(Debug)]
pub struct Answering {
    pub request: HarnessRequestId,
    /// The complete question this form answers. A deferred preview never
    /// becomes an editor.
    pub body: RequestBody,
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
    pub workspace: Option<WorkspaceReplica>,
    pub harnesses: Vec<Harness>,
    pub environments: Vec<Environment>,
    pub thread: Option<ThreadId>,
    pub state: Option<ThreadState>,
    pub transcript: Transcript,
    pub editor: Editor,
    pub pick: Option<Pick>,
    pub completion: Option<Completion>,
    pub answering: Option<Answering>,
    loading_request: Option<HarnessRequestId>,
    pub options: render::Options,
    /// Files or images queued to upload and attach to the next prompt.
    pub attachments: Vec<DraftAttachment>,
    /// Active filter tab in `/resume`.
    resume_view: ResumeView,
    /// Active harness filter tab in the unified Harness & Model picker.
    model_tab: usize,
    /// Paginated session import state.
    import: ImportBrowser,
    /// The watched checkout's status.
    pub git: Option<GitStatus>,
    files_generation: u64,
    /// Issues harness list and model probe requests in order.
    harness_generation: u64,
    /// The request whose harness list `harnesses` holds. A probe issued
    /// before it is older than that list and must not replace its entry.
    harnesses_listed: u64,
    /// Bumped when `state.cwd` changes, invalidating cached tool headers.
    pub cwd_generation: u64,
    /// Force a clear and full redraw on the next frame (e.g., thread switch).
    pub reset_screen: bool,
    /// Position-independent sequences for the next frame.
    pub control: Vec<String>,
    effects: Vec<Effect>,
    /// A launch is in flight.
    pub launching: bool,
    /// Prompts on their way to the server, kept to put back in the editor
    /// when one fails.
    submissions: HashMap<IdempotencyKey, Submitted>,
    /// The key of a submission whose outcome is unknown, reused when the
    /// same prompt is submitted again so the server runs it once.
    retry: Option<(IdempotencyKey, [u8; 32])>,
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
    draft: draft::DraftSync,
}

impl App {
    pub fn new(ctx: Context, settings: Settings) -> Self {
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
            files_generation: 0,
            harness_generation: 0,
            harnesses_listed: 0,
            cwd_generation: 0,
            reset_screen: false,
            draft: draft::DraftSync::default(),
            control: Vec::new(),
            effects: Vec::new(),
            launching: false,
            submissions: HashMap::new(),
            retry: None,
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
        self.workspace.as_ref()?.summary(thread)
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

    /// Whether the current request body is being read over the content plane.
    pub fn request_loading(&self) -> bool {
        self.request()
            .is_some_and(|request| self.loading_request == Some(request.id))
    }

    /// The open thread's harness, or the one a new thread would launch with.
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
        viz_client::placement::launch_harness(
            self.settings.harness.as_deref(),
            project,
            &self.harnesses,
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
                let rev = snapshot.seq;
                self.workspace = Some(WorkspaceReplica::from_snapshot(
                    snapshot.seq,
                    snapshot.state,
                ));
                self.sync_draft_from_snapshot(rev);
                if self.pick.as_ref().is_some_and(|pick| pick.title == THREADS) {
                    self.open_threads();
                }
            }
            Change::Workspace { seq, changes } => {
                let mut draft_events = Vec::new();
                if let Some(workspace) = &mut self.workspace {
                    for change in &changes {
                        match change {
                            viz_client::protocol::WorkspaceChange::DraftUpsert { draft } => {
                                draft_events.push((draft.id, Some(draft.as_ref().clone())));
                            }
                            viz_client::protocol::WorkspaceChange::DraftRemoved { draft } => {
                                draft_events.push((*draft, None));
                            }
                            _ => {}
                        }
                    }
                    workspace.apply_batch(seq, changes);
                }
                for (id, draft) in draft_events {
                    match draft {
                        Some(draft) => self.on_remote_draft_upsert(&draft, seq),
                        None => self.on_remote_draft_removed(id, seq),
                    }
                }
                self.prune_draft_writes(seq);
            }
            Change::ThreadSnapshot { thread, state } if Some(thread) == self.thread => {
                let state = *state;
                let ingested =
                    self.transcript
                        .baseline(state.page, state.state.live.as_ref(), state.resumed);
                self.set_state(state.state);
                self.apply_ingested(ingested);
                self.load_draft(thread);
            }
            Change::Thread { thread, change } if Some(thread) == self.thread => match change {
                ThreadChange::Upsert(entries) => {
                    let ingested = self.transcript.append(entries);
                    self.apply_ingested(ingested);
                }
                ThreadChange::State(state) => self.set_state(*state),
                ThreadChange::Live(delta) => self.transcript.live(delta),
                ThreadChange::Reset | ThreadChange::Cursor => {}
            },
            Change::ThreadRemoved { thread } if Some(thread) == self.thread => {
                self.thread = None;
                self.state = None;
                self.transcript = crate::transcript::Transcript::default();
                self.git = None;
            }
            Change::Git { thread, status } if Some(thread) == self.thread => self.git = status,
            Change::Harnesses => {
                let generation = self.next_harness_generation();
                self.effects
                    .push(Effect::Job(Job::Harnesses { generation }));
            }
            Change::ThreadSnapshot { .. }
            | Change::Thread { .. }
            | Change::ThreadRemoved { .. }
            | Change::Git { .. } => {}
        }
    }

    /// Resets session state after switching to a different environment.
    pub fn reset_for_environment(
        &mut self,
        environment: &str,
        same_host: bool,
        project: Option<String>,
        register: bool,
    ) {
        environment.clone_into(&mut self.ctx.environment);
        self.ctx.same_host = same_host;
        self.settings = Settings {
            project,
            register,
            ..Settings::default()
        };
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
        self.unseen = None;
        self.run_started = None;
        self.cost = None;
        self.last_answer = None;
        self.pending_prompt = None;
        self.launching = false;
        self.draft = draft::DraftSync::default();
        self.transcript.reset();
        self.reset_screen = true;
        self.say(Line::styled(
            format!("── environment: {environment} ──"),
            theme::dim(),
        ));
    }

    pub fn on_outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Submitted { id, outcome } => self.on_submitted(id, outcome),
            Outcome::Imported(launched) => {
                self.switch_to(launched.thread, None);
                self.flash("Imported session");
            }
            Outcome::History {
                thread,
                before,
                page,
            } => {
                if self.thread == Some(thread) {
                    let ingested = self.transcript.older(before, page);
                    self.apply_ingested(ingested);
                }
            }
            Outcome::Diff { thread, diff } => {
                if self.thread == Some(thread) {
                    self.show_patches(&diff);
                }
            }
            Outcome::Harnesses {
                generation,
                harnesses,
            } => {
                if generation > self.harnesses_listed {
                    self.harnesses_listed = generation;
                    self.harnesses = harnesses;
                    self.maybe_fetch_harness_options();
                }
            }
            Outcome::HarnessOptions {
                generation,
                harness,
            } => {
                if generation > self.harnesses_listed
                    && let Some(entry) = self.harnesses.iter_mut().find(|h| h.id == harness.id)
                {
                    *entry = harness;
                }
            }
            Outcome::Environments(environments) => self.on_environments(environments),
            Outcome::Files { generation, files } => {
                if generation == self.files_generation
                    && let Some(token) = self.editor.completion_token()
                    && token.trigger == Trigger::File
                {
                    let items = completion::match_files(files);
                    self.completion = Completion::new(Trigger::File, token.range, items);
                }
            }
            Outcome::Moved(moved) => self.on_moved(moved),
            Outcome::Unqueued {
                thread,
                input,
                edit,
            } => self.on_unqueued(thread, &input, edit),
            Outcome::RequestBody {
                thread,
                request,
                body,
            } => self.request_body(thread, request, body),
            Outcome::Hydrated {
                thread,
                entry,
                data,
            } => self.hydrated(thread, entry, data),
            Outcome::Worktrees(worktrees) => self.pick_worktree(worktrees),
            Outcome::Branches { branches, default } => {
                self.pick_branches(branches, default.as_deref());
            }
            Outcome::WorktreeRemoved { path } => {
                self.say(Line::styled(
                    format!("Removed worktree {path}"),
                    theme::dim(),
                ));
            }
            Outcome::WorktreeDirty { path } => self.confirm_force_remove_worktree(path),
            Outcome::HarnessSessions {
                harness,
                supported,
                sessions,
                next,
                append,
            } => self.show_import_sessions(&harness, supported, sessions, next, append),
            Outcome::Search { query, hits } => self.pick_search(&query, hits),
            Outcome::DraftSynced { draft, ticket, rev } => self.on_draft_synced(draft, ticket, rev),
            Outcome::DraftFailed {
                draft,
                ticket,
                action,
                error,
            } => self.on_draft_failed(draft, ticket, action, &error),
            Outcome::Done => {}
            Outcome::Failed { action, error } => self.on_failed(action, &error),
        }
    }

    fn on_environments(&mut self, environments: Vec<Environment>) {
        let open = self.environments.is_empty()
            && self
                .notice
                .as_ref()
                .is_some_and(|(msg, _)| msg == "Loading environments…");
        self.environments = environments;
        if open {
            self.open_environments();
        }
    }

    fn on_moved(&mut self, moved: Moved) {
        let place = moved
            .worktree
            .and_then(|worktree| worktree.branch)
            .map_or_else(
                || "the project checkout".to_owned(),
                |branch| format!("⎇ {branch}"),
            );
        self.say(Line::styled(format!("Moved to {place}"), theme::dim()));
    }

    fn on_failed(&mut self, action: &'static str, error: &str) {
        self.say(Line::styled(
            format!("✗ Couldn’t {action}: {error}"),
            theme::error(),
        ));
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
        if self.state.as_ref().map(|prev| prev.cwd.as_str()) != Some(state.cwd.as_str()) {
            self.cwd_generation = self.cwd_generation.wrapping_add(1);
        }
        self.state = Some(state);
        self.open_pending();
    }

    /// Opens the first pending form, after fetching its full body when the
    /// server projected it into a state page.
    fn open_pending(&mut self) {
        let Some(thread) = self.thread else {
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
            if self.loading_request != Some(id) {
                self.loading_request = Some(id);
                self.effects.push(Effect::Job(Job::RequestBody {
                    thread,
                    request: id,
                }));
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

    /// Replaces a projected question body and opens its form.
    fn request_body(
        &mut self,
        thread: ThreadId,
        request: HarnessRequestId,
        body: Result<RequestBody, String>,
    ) {
        if self.thread != Some(thread) || self.loading_request != Some(request) {
            return;
        }
        self.loading_request = None;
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
            Err(error) => self.say(Line::styled(
                format!("✗ Couldn’t load the question: {error}"),
                theme::error(),
            )),
        }
    }

    /// Applies side effects from newly ingested transcript entries and starts
    /// non-blocking hydration fetches for trimmed entries.
    fn apply_ingested(&mut self, ingested: Ingested) {
        if ingested.prompt_committed {
            self.pending_prompt = None;
            // A prompt mark tells the terminal a new prompt began, which
            // drops working and blocked status records.
            self.reported = None;
            self.reported_agents.clear();
        }
        if let Some(answer) = ingested.last_answer {
            self.last_answer = Some(answer);
        }
        if let Some(cost) = ingested.cost {
            self.cost = Some(cost);
        }
        if let Some(thread) = self.thread {
            if let Some(before) = ingested.older {
                self.effects
                    .push(Effect::Job(Job::History { thread, before }));
            }
            for request in ingested.hydrate {
                self.effects.push(Effect::Job(Job::Hydrate {
                    thread,
                    entry: request.entry,
                }));
            }
        }
    }

    /// Replaces a stored entry with its full content in place, or leaves it
    /// trimmed if the fetch failed.
    fn hydrated(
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

    /// Appends a single TUI-local line to the transcript.
    pub fn say(&mut self, line: Line<'static>) {
        self.transcript.push_note(vec![line]);
    }

    /// Appends a block of TUI-local lines to the transcript.
    pub(super) fn say_lines(&mut self, lines: Vec<Line<'static>>) {
        self.transcript.push_note(lines);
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

    /// Active OSC 7501 status sequences to re-emit after a full clear and
    /// redraw, which replays OSC 133 prompt marks.
    pub fn reassert_reports(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(status) = &self.reported {
            out.push(osc::program_status(status));
            out.push(osc::progress(status.state));
        }
        out.extend(self.reassert_agent_reports());
        out
    }

    fn program_status(&self) -> osc::Status {
        let title = self.title().map(str::to_owned);
        if let Some(request) = self.request() {
            let message = match &request.body {
                RequestBodyView::Inline(RequestBody::Question { message, .. })
                | RequestBodyView::Deferred {
                    message_preview: message,
                } => message.clone(),
            };
            return osc::Status {
                state: osc::State::Blocked(osc::Blocked::Question),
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

    // ----- Attachments & Clipboard --------------------------------------

    /// Remaining attachment byte budget for the current prompt.
    pub fn remaining_attachment_bytes(&self) -> usize {
        let used: usize = self.attachments.iter().map(|att| att.bytes.len()).sum();
        limits::ATTACHMENT_TOTAL_BYTES.saturating_sub(used)
    }

    pub(super) fn attach_command(&mut self, args: &str) {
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

    fn attach_files(&mut self, paths: &[PathBuf]) {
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

    /// Handles the result of a `Ctrl+V` clipboard read (local or OSC 5522).
    pub fn on_clipboard(&mut self, content: ClipboardContent) {
        match content {
            ClipboardContent::Attachments(loaded) => self.add_attachments(loaded, Vec::new()),
            ClipboardContent::Text(text) => {
                self.editor.paste(&text);
                self.refresh_completion();
            }
            ClipboardContent::Empty => self.flash("Nothing to paste from clipboard"),
            ClipboardContent::Error(err) => self.flash(err),
        }
    }

    // ----- Keys ---------------------------------------------------------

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
        if self.answering.is_none()
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self
                .request()
                .is_some_and(|request| matches!(request.body, RequestBodyView::Deferred { .. }))
        {
            self.open_pending();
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
        if !self.editor.is_empty() || !self.attachments.is_empty() {
            self.editor.clear();
            self.attachments.clear();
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
            KeyCode::Enter if shift || alt => self.editor_newline(),
            KeyCode::Char('j') if ctrl => self.editor_newline(),
            KeyCode::Enter => self.editor_enter(),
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
            KeyCode::Char('v') if ctrl => {
                self.effects.push(Effect::PasteClipboard);
                return;
            }
            KeyCode::BackTab => self.editor_backtab(),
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
            KeyCode::Up if alt => self.edit_last_queued(),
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
            KeyCode::Tab => self.editor_tab(),
            KeyCode::Char(ch) if !ctrl && !alt => {
                let mut buffer = [0; 4];
                self.editor.insert(ch.encode_utf8(&mut buffer));
            }
            _ => return,
        }
        self.refresh_completion();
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
            | viz_draft_markdown::TabOutcome::Unhandled => self.cycle_thinking(),
        }
    }

    /// Handles a key while suggestions are shown; `false` passes it on.
    fn completion_key(&mut self, key: KeyEvent) -> bool {
        let Some(completion) = &mut self.completion else {
            return false;
        };
        match key.code {
            KeyCode::Up => completion.up(),
            KeyCode::Down => completion.down(),
            KeyCode::Left if completion.trigger == Trigger::Model => {
                if !completion.cycle_thinking(-1) {
                    return false;
                }
            }
            KeyCode::Right if completion.trigger == Trigger::Model => {
                if !completion.cycle_thinking(1) {
                    return false;
                }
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
        let range = completion.range;
        let effective_thinking = item.effective_thinking(completion.thinking);
        let thinking_levels = item.thinking_levels;
        match item.action {
            Action::Command(candidate) => {
                if submit && !candidate.takes_args() {
                    self.editor.set_text(format!("/{}", item.label));
                    self.submit();
                } else {
                    self.editor.set_text(format!("/{} ", item.label));
                }
            }
            Action::Mention { target, directory } => {
                let label = item.insert.strip_suffix(' ').unwrap_or(&item.insert);
                self.editor
                    .replace_with_reference(range, label, target, !directory);
                if directory {
                    self.refresh_completion();
                }
            }
            Action::Model {
                harness_id,
                model_value,
                model_label,
            } => {
                let thinking = effective_thinking.and_then(|idx| thinking_levels.get(idx));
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
                    .replace_with_reference(range, &format!("^{text}"), target, true);
            }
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

    /// Unified completion refresh for `/`, `@`, `$`, `^`, and `&`.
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
            Trigger::Slash => {
                let items = completion::match_commands(&query, self.commands());
                let prev_selected = self
                    .completion
                    .as_ref()
                    .filter(|c| c.trigger == Trigger::Slash)
                    .map_or(0, |c| c.selected);
                self.completion = Completion::new(Trigger::Slash, range, items).map(|mut c| {
                    c.selected = prev_selected.min(c.items.len().saturating_sub(1));
                    c
                });
            }
            Trigger::Skill => {
                let items = completion::match_skills(&query, self.commands());
                self.completion = Completion::new(Trigger::Skill, range, items);
            }
            Trigger::Model => {
                let active_harness = self.harness().map(|h| h.id.as_str());
                let active_options = self.options();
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
                if let Some(root) = self.file_root() {
                    self.files_generation += 1;
                    self.effects.push(Effect::Job(Job::Files {
                        root,
                        query,
                        generation: self.files_generation,
                    }));
                } else {
                    self.completion = None;
                }
            }
        }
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
        self.editor.apply_external_edit(text);
        self.refresh_completion();
        self.track_draft();
    }

    /// Submits `text` as if typed, such as a prompt given on the command line.
    pub fn submit_text(&mut self, text: &str) {
        self.editor.set_text(text);
        self.submit();
    }

    /// Sends the prompt; a running turn stops for it.
    fn submit(&mut self) {
        if self.editor.text().trim().is_empty() && self.attachments.is_empty() {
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
        let draft = self.editor.submit_draft();
        let submitted = draft.clone();
        let text = &draft.text;
        if !text.trim().is_empty() {
            self.effects.push(Effect::Remember(text.to_owned()));
        }
        self.completion = None;
        let attachments = std::mem::take(&mut self.attachments);
        let mut prompt = codec::encode(&draft);
        for attachment in &attachments {
            prompt.append_attachment(PromptAttachment {
                id: attachment.id.to_string(),
                name: attachment.name.clone(),
                mime: attachment.mime.clone(),
            });
        }
        let pending_display = if text.trim().is_empty() && !attachments.is_empty() {
            attachments
                .iter()
                .map(|att| format!("📎 {}", att.name))
                .collect::<Vec<_>>()
                .join("  ")
        } else {
            draft.text
        };
        let environment = &self.ctx.environment;
        let (submission, fingerprint) = if let Some(thread) = self.thread {
            // Input to a working thread waits in its queue, which the server
            // publishes; only an idle thread's prompt shows as pending.
            if !self.working() {
                self.pending_prompt = Some(pending_display);
            }
            let input = SendInput {
                thread,
                prompt: Some(prompt),
                request_id: None,
            };
            let fingerprint = fingerprint(environment, &input);
            (Submission::Send(input), fingerprint)
        } else {
            let launch = self.settings.launch(Some(prompt));
            let fingerprint = fingerprint(environment, &(&launch, self.settings.register));
            self.launching = true;
            self.pending_prompt = Some(pending_display);
            let submission = Submission::Launch {
                launch: Box::new(launch),
                register: self.settings.register,
            };
            (submission, fingerprint)
        };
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
        self.effects.push(Effect::Job(Job::Submit {
            id,
            submission,
            attachments,
        }));
        if self.thread.is_some() {
            self.flush_draft();
        }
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
                self.clear_launch_draft();
                self.thread = Some(thread);
                self.state = None;
                self.effects.push(Effect::Watch(thread));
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

    /// Puts a failed submission back in an empty editor for the thread it
    /// was meant for. `retry` keeps its key, for an outcome that is unknown.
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
            self.effects.push(Effect::Job(Job::Stop(thread)));
            self.flash("Interrupting…");
        }
    }

    /// Leaves the current thread for `thread`, marking the switch in
    /// scrollback with `title`, or the thread's own title when known.
    fn switch_to(&mut self, thread: ThreadId, title: Option<String>) {
        if self.thread == Some(thread) {
            return;
        }
        self.leave_draft();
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
        self.reset_screen = true;
        let title = title
            .or_else(|| self.summary().map(|summary| summary.title.clone()))
            .unwrap_or_else(|| thread.short());
        self.say(Line::styled(format!("── {title} ──"), theme::dim()));
        self.effects.push(Effect::Watch(thread));
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn app() -> App {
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
    fn first_prompt_launches_with_the_settings() {
        let mut app = app();
        app.settings.project = Some("/tmp/project".into());
        app.settings.register = true;
        app.editor.insert("hello");
        app.submit();
        let effects = app.take_effects();
        let Some(Effect::Job(Job::Submit {
            submission: Submission::Launch { launch, register },
            ..
        })) = effects.last()
        else {
            panic!("expected a launch, got {effects:?}");
        };
        assert!(*register);
        assert_eq!(launch.placement.project.as_deref(), Some("/tmp/project"));
        assert_eq!(app.pending_prompt.as_deref(), Some("hello"));
    }

    /// A prompt whose outcome is unknown comes back to the editor, and an
    /// unchanged resubmission reuses its key so the server runs it once.
    #[test]
    fn an_unknown_submission_retries_under_the_same_key() {
        fn submitted(app: &mut App) -> IdempotencyKey {
            app.take_effects()
                .into_iter()
                .find_map(|effect| match effect {
                    Effect::Job(Job::Submit { id, .. }) => Some(id),
                    _ => None,
                })
                .expect("a submission")
        }

        let mut app = app();
        app.thread = Some(ThreadId::from_u128(1));
        app.take_effects();
        app.submit_text("hello");
        let first = submitted(&mut app);
        assert!(app.editor.is_empty());
        app.on_outcome(Outcome::Submitted {
            id: first.clone(),
            outcome: SubmissionOutcome::Unknown,
        });
        assert_eq!(app.editor.text(), "hello");
        app.submit();
        assert_eq!(submitted(&mut app), first);
        app.on_outcome(Outcome::Submitted {
            id: first.clone(),
            outcome: SubmissionOutcome::Unknown,
        });
        app.editor.insert(" again");
        app.submit();
        assert_ne!(submitted(&mut app), first);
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

    fn transcript_text(app: &App) -> String {
        let cwd = app.state.as_ref().map(|state| state.cwd.as_str());
        app.transcript.plain_text(app.options, cwd)
    }

    fn finished_tool(key: &str, output: &str) -> viz_client::protocol::TranscriptEntry {
        let mut tool = viz_client::protocol::ToolCall::new(key.to_owned());
        tool.title = "build".to_owned();
        tool.status = viz_client::protocol::ToolCallStatus::Completed;
        tool.display_output = Some(output.to_owned());
        viz_client::protocol::TranscriptEntry {
            key: key.to_owned(),
            order: 0,
            body: viz_client::protocol::Body::Tool(Box::new(tool)),
        }
    }

    #[test]
    fn trimmed_entries_render_immediately_and_hydrate_in_place() {
        let mut app = app();
        let thread = ThreadId::from_u128(1);
        app.thread = Some(thread);
        app.take_effects();
        let trimmed = EntryId::from_u128(1);
        app.on_change(Change::Thread {
            thread,
            change: ThreadChange::Upsert(vec![
                viz_client::protocol::Entry {
                    rev: 0,
                    id: trimmed,
                    full: Some(2_000),
                    data: EntryData::Transcript(finished_tool("t:0", "first lines")),
                },
                viz_client::protocol::Entry {
                    rev: 0,
                    id: EntryId::from_u128(2),
                    full: None,
                    data: EntryData::Continued,
                },
            ]),
        });
        let initial = transcript_text(&app);
        assert!(initial.contains("first lines"));
        assert!(
            initial.contains("continued"),
            "later entries render without blocking on hydration"
        );
        assert!(app.take_effects().iter().any(|effect| matches!(
            effect,
            Effect::Job(Job::Hydrate { entry, .. }) if *entry == trimmed
        )));

        let full = EntryData::Transcript(finished_tool("t:0", "first lines\nthe real ending"));
        app.hydrated(thread, trimmed, Ok((0, Box::new(full))));
        let text = transcript_text(&app);
        assert!(text.contains("the real ending"));
        assert!(!text.contains("shortened by the server"));
        assert!(text.contains("continued"));
    }

    #[test]
    fn hydrated_tool_output_over_preview_cap_shows_real_ending() {
        let mut app = app();
        let thread = ThreadId::from_u128(1);
        app.thread = Some(thread);
        let trimmed = EntryId::from_u128(1);
        app.on_change(Change::Thread {
            thread,
            change: ThreadChange::Upsert(vec![viz_client::protocol::Entry {
                rev: 0,
                id: trimmed,
                full: Some(20_000),
                data: EntryData::Transcript(finished_tool("t:0", "prefix")),
            }]),
        });

        let big = format!("{}\nfinal marker line", "x".repeat(12_000));
        app.hydrated(
            thread,
            trimmed,
            Ok((
                0,
                Box::new(EntryData::Transcript(finished_tool("t:0", &big))),
            )),
        );
        let text = transcript_text(&app);
        assert!(
            text.contains("final marker line"),
            "expected the real ending past 8k chars, got: {text}"
        );
    }

    #[test]
    fn a_failed_fetch_keeps_the_trimmed_entry() {
        let mut app = app();
        let thread = ThreadId::from_u128(1);
        app.thread = Some(thread);
        let trimmed = EntryId::from_u128(1);
        app.on_change(Change::Thread {
            thread,
            change: ThreadChange::Upsert(vec![viz_client::protocol::Entry {
                rev: 0,
                id: trimmed,
                full: Some(2_000),
                data: EntryData::Transcript(finished_tool("t:0", "first lines")),
            }]),
        });
        app.hydrated(thread, trimmed, Err("gone".to_owned()));
        let text = transcript_text(&app);
        assert!(text.contains("first lines"));
        assert!(text.contains("shortened by the server; the full entry is 2 KB"));
    }

    #[test]
    fn ctrl_o_and_ctrl_t_rerender_earlier_transcript_entries() {
        let mut app = app();
        let thread = ThreadId::from_u128(1);
        app.thread = Some(thread);
        let output = (1..=12)
            .map(|n| format!("line-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.on_change(Change::Thread {
            thread,
            change: ThreadChange::Upsert(vec![
                viz_client::protocol::Entry {
                    rev: 0,
                    id: EntryId::from_u128(1),
                    full: None,
                    data: EntryData::Transcript(viz_client::protocol::TranscriptEntry {
                        key: "t:0".into(),
                        order: 0,
                        body: viz_client::protocol::Body::Thought(viz_client::protocol::Segment {
                            text: "first thought\nsecond thought detail".into(),
                            message: "m".into(),
                            started_at: None,
                            ended_at: None,
                        }),
                    }),
                },
                viz_client::protocol::Entry {
                    rev: 0,
                    id: EntryId::from_u128(2),
                    full: None,
                    data: EntryData::Transcript(finished_tool("t:1", &output)),
                },
            ]),
        });

        let collapsed = transcript_text(&app);
        assert!(!collapsed.contains("second thought detail"));
        assert!(!collapsed.contains("line-1\n"));
        assert!(collapsed.contains("ctrl+o to expand"));

        app.key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        app.key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));

        let expanded = transcript_text(&app);
        assert!(expanded.contains("second thought detail"));
        assert!(expanded.contains("line-1"));
        assert!(!expanded.contains("ctrl+o to expand"));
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

    #[test]
    fn model_probe_replaces_the_harness_unless_a_newer_list_arrived() {
        use viz_client::protocol::{
            ConfigOption, DependentChoice, DependentOption, HarnessIcon, OptionChoice, OptionKind,
            OptionRole,
        };

        let mut app = app();
        app.harnesses = vec![Harness {
            id: "claude".into(),
            name: "Claude Code".into(),
            icon: HarnessIcon::Claude,
            default: true,
            options: vec![ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                description: None,
                category: Some("model".into()),
                kind: OptionKind::Select,
                value: OptionValue::Select("sonnet".into()),
                choices: vec![
                    OptionChoice {
                        value: "sonnet".into(),
                        name: "Sonnet".into(),
                        description: None,
                        group: None,
                        thinking: None,
                    },
                    OptionChoice {
                        value: "opus".into(),
                        name: "Opus".into(),
                        description: None,
                        group: None,
                        thinking: None,
                    },
                ],
            }],
            commands: Vec::new(),
        }];
        app.take_effects();
        app.submit_text("/model");
        let pick = app.pick.as_mut().expect("unified picker open");
        pick.set_query("opus".into());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.settings.harness.as_deref(), Some("claude"));
        assert_eq!(app.settings.model.as_deref(), Some("opus"));
        let probe = app
            .take_effects()
            .into_iter()
            .find_map(|eff| match eff {
                Effect::Job(Job::HarnessOptions {
                    generation,
                    harness,
                    model,
                }) if harness == "claude" && model == "opus" => Some(generation),
                _ => None,
            })
            .expect("probes the model's options");

        // The server's entry after the probe carries the model's levels.
        let listed = app.harnesses[0].clone();
        let mut probed = listed.clone();
        probed.options[0].choices[1].thinking = Some(DependentOption {
            id: "effort".into(),
            name: "Effort".into(),
            description: None,
            value: OptionValue::Select("high".into()),
            choices: vec![DependentChoice {
                value: "high".into(),
                name: "High".into(),
                description: None,
            }],
        });

        // A list requested after the probe is newer than the probe's entry,
        // so the late probe reply must not replace it.
        let generation = app.next_harness_generation();
        app.on_outcome(Outcome::Harnesses {
            generation,
            harnesses: vec![listed],
        });
        app.on_outcome(Outcome::HarnessOptions {
            generation: probe,
            harness: probed.clone(),
        });
        assert_eq!(app.current_value(OptionRole::Thinking), None);

        // Otherwise the probe's entry replaces the harness.
        let generation = app.next_harness_generation();
        app.on_outcome(Outcome::HarnessOptions {
            generation,
            harness: probed,
        });
        assert_eq!(
            app.current_value(OptionRole::Thinking).as_deref(),
            Some("High")
        );
    }

    #[test]
    fn resume_picker_switches_tabs_between_project_active_done_and_archived() {
        use viz_client::protocol::{Lifecycle, Shelf};

        let mut app = app();
        app.settings.project = Some("/repo/a".into());
        let make =
            |id: u128, title: &str, project: &str, shelf: Shelf, archived: bool| ThreadSummary {
                id: ThreadId::from_u128(id),
                title: title.into(),
                harness: "claude".into(),
                harness_name: "Claude".into(),
                model: Some("Opus".into()),
                thinking: None,
                project: Some(project.into()),
                worktree: None,
                parent: None,
                parent_environment: None,
                status: ThreadStatus::Idle,
                shelf,
                attention: None,
                waiting_on: 0,
                lifecycle: Lifecycle {
                    archived,
                    ..Lifecycle::default()
                },
                last_input_at: None,
                updated_at: i64::try_from(id).unwrap_or(0),
            };
        app.workspace = Some(WorkspaceReplica::from_snapshot(
            1,
            viz_client::protocol::WorkspaceSnapshot {
                draft_summaries: Vec::new(),
                projects: Vec::new(),
                threads: vec![
                    make(1, "Here", "/repo/a", Shelf::Active, false),
                    make(2, "Other", "/repo/b", Shelf::Active, false),
                    make(3, "Finished", "/repo/a", Shelf::Settled, false),
                    make(4, "Old", "/repo/a", Shelf::Settled, true),
                ],
                delegated: Vec::new(),
                drafts: Vec::new(),
            },
        ));
        app.open_threads();
        let tab0 = app
            .pick
            .as_ref()
            .expect("resume open")
            .selected()
            .expect("item")
            .label
            .clone();
        assert!(tab0.contains("Here") || tab0.contains("Finished"));

        // Tab -> Active -> Done -> Archived
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)); // Active
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)); // Done
        let done_label = app
            .pick
            .as_ref()
            .expect("done")
            .selected()
            .expect("item")
            .label
            .clone();
        assert!(done_label.contains("Finished"), "got {done_label}");
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)); // Archived
        let archived_label = app
            .pick
            .as_ref()
            .expect("archived")
            .selected()
            .expect("item")
            .label
            .clone();
        assert!(archived_label.contains("Old"), "got {archived_label}");
    }

    #[test]
    fn dirty_worktree_removal_offers_force_confirmation() {
        let mut app = app();
        app.take_effects();
        app.on_outcome(Outcome::WorktreeDirty {
            path: "/tmp/wt".into(),
        });
        let pick = app.pick.as_mut().expect("force confirm picker");
        pick.down();
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.take_effects().iter().any(|eff| matches!(
            eff,
            Effect::Job(Job::RemoveWorktree(RemoveWorktree { path, force: true }))
                if path == "/tmp/wt"
        )));
    }

    #[test]
    fn env_picker_emits_switch_environment_effect() {
        use viz_client::protocol::EnvironmentStatus;

        let mut app = app();
        app.environments = vec![
            Environment {
                id: "test".into(),
                status: EnvironmentStatus::Local,
                url: None,
            },
            Environment {
                id: "remote-box".into(),
                status: EnvironmentStatus::Reachable,
                url: None,
            },
        ];
        app.take_effects();
        app.submit_text("/env");
        let pick = app.pick.as_mut().expect("env picker");
        pick.set_query("remote".into());
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.take_effects().iter().any(|eff| matches!(
            eff,
            Effect::SwitchEnvironment(env) if env == "remote-box"
        )));
    }

    #[test]
    fn markdown_editor_handles_fences_lists_and_code_completion_guard() {
        let mut app = app();
        app.take_effects();

        // Plain Enter inside a fenced code block inserts an indented newline
        // instead of submitting.
        app.editor.set_text("```rust\n  let x = 1;");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "```rust\n  let x = 1;\n  ");
        assert!(
            app.take_effects().is_empty(),
            "Enter inside code fence must not submit"
        );

        // Shift+Enter continues numbered lists and Tab/BackTab
        // indents/outdents.
        app.editor.set_text("1. first");
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.editor.text(), "1. first\n2. ");
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.editor.text(), "1. first\n  2. ");
        app.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.editor.text(), "1. first\n2. ");

        // Inline code suppresses mention completion triggers.
        app.editor.set_text("check `$HOME");
        app.refresh_completion();
        assert!(app.completion.is_none());
    }
}
