//! The client state every frontend shares.
//!
//! A frontend feeds [`Core::update`] its messages in order and acts on the
//! effects it returns. The core reads no clock, filesystem or socket, so a
//! sequence of messages always folds to the same state.

/// Thread management and search jobs.
pub mod directory;
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

use viz_protocol::{
    DraftId, Environment, FileRoot, GitFailure, GitObservation, ThreadChange, ThreadId,
    ThreadStatus, ThreadSummary, TriageAction, TriageThread, WorkspaceChange,
};

use crate::{
    Error, SessionId,
    catalog::{Catalog, CatalogEffect, Reply, Request},
    draft::{DraftEffect, DraftMsg, DraftSync, PendingSubmission},
    session::{Change, SessionEvent, WatchId, WatchRequest},
    triage::{ThreadQuery, ThreadTriage as _},
    workspace::{Owner, Subagent, WorkspaceReplica},
};

/// What a frontend knows of its server, folded from [`Msg`]s.
#[derive(Debug, Default)]
pub struct Core {
    endpoint: Option<String>,
    link: Link,
    latest: Option<SessionId>,
    /// The environment the frontend switched to, if any. A baseline from
    /// another environment comes from a connection made before the switch.
    pub(crate) owner: Owner,
    environments: Vec<Environment>,
    pub(crate) replicas: std::collections::BTreeMap<Owner, WorkspaceReplica>,
    target: Target,
    pub(crate) drafts: DraftSync,
    after_flush: Option<AfterFlush>,
    parked: HashMap<String, DraftSync>,
    watch: Watch,
    /// Committed history of the installed thread watch.
    ingestion: crate::thread::Ingestion,
    questions: crate::action::Questions,
    /// The working directory the live thread watch last reported.
    cwd: Option<(ThreadId, String)>,
    git: GitWatch,
    /// Current session catalog and picker requests.
    catalog: Catalog,
    tickets: crate::Ticket,
    searches: directory::Searches,
    back: Vec<ThreadId>,
    forward: Vec<ThreadId>,
}

#[derive(Debug)]
enum AfterFlush {
    Quit,
    Switch(String, Option<ThreadId>),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    #[default]
    Home,
    Launch(DraftId),
    Thread(ThreadId),
}

/// A replacement keeps its predecessor live until its own baseline arrives.
/// Failure returns to that stream, reopens the session's actual predecessor,
/// or turns the watch off.
#[derive(Debug, Default, Clone, Copy)]
enum Watch {
    #[default]
    Off,
    Installing {
        request: WatchRequest,
        previous: Option<WatchRequest>,
    },
    Live(WatchRequest),
}

/// The checkout whose Git status is shown: the target thread's, read from
/// the directory it works in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Checkout {
    thread: ThreadId,
    cwd: String,
}

/// The Git status watch for the target thread's checkout. It changes only
/// while online, so the session restores a live watch across reconnects.
#[derive(Debug, Default)]
enum GitWatch {
    #[default]
    Off,
    /// Following `checkout`; `request` is the watch the frontend issued.
    On {
        checkout: Checkout,
        request: Option<WatchId>,
    },
    /// Watching `checkout` failed. It is not retried until the checkout
    /// to follow changes.
    Failed(Checkout),
}

impl GitWatch {
    const fn checkout(&self) -> Option<&Checkout> {
        match self {
            Self::On { checkout, .. } | Self::Failed(checkout) => Some(checkout),
            Self::Off => None,
        }
    }

    /// Whether an answer to `request` on `thread` is for the watch followed
    /// now.
    fn follows(&self, request: WatchId, thread: ThreadId) -> bool {
        matches!(
            self,
            Self::On { checkout, request: Some(issued) }
                if *issued == request && checkout.thread == thread
        )
    }
}

/// What a frontend does for the Git status it shows.
#[derive(Debug)]
pub enum GitEffect {
    /// Watch the checkout of this thread in place of any other, and feed the
    /// watch back as [`Msg::GitIssued`]; its status starts unknown.
    Watch(ThreadId),
    /// Stop watching a checkout; no status is shown.
    Unwatch,
    /// The followed checkout's status.
    Status(GitObservation),
    /// Watching the followed checkout failed; it is not retried.
    Failed(Error),
}

/// The state of the connection to the server.
#[derive(Debug, Clone, Default)]
pub enum Link {
    /// A dial or handshake is in progress.
    #[default]
    Connecting,
    /// A session completed its handshake and installed its baselines.
    Online(Online),
    /// The server speaks an incompatible protocol or identity.
    Incompatible(String),
    /// Tailnet policy permanently refused admission.
    Refused(viz_protocol::Refusal),
    /// The connection failed or dropped for another reason; the session
    /// retries on its own.
    Failed(String),
}

/// A live session.
#[derive(Debug, Clone)]
pub struct Online {
    pub session: SessionId,
    /// The environment serving this session.
    pub environment: String,
    /// The server's version.
    pub version: String,
    /// Whether workspace paths are on this machine's filesystem.
    pub same_host: bool,
}

/// An input to [`Core::update`].
#[derive(Debug)]
pub enum Msg {
    /// Submit the current draft or complete an attempt.
    Submission(crate::draft::SubmissionMsg),
    /// Editor changes, timers and draft RPC replies.
    Draft(Box<DraftMsg>),
    Retry,
    /// An event from the session task.
    Session(Box<SessionEvent>),
    Open(ThreadId),
    Home,
    Launch(DraftId),
    Back,
    Forward,
    Parent,
    Focus(ThreadId),
    Switch(String, Option<ThreadId>),
    /// Feed back synchronously before draining any more session events.
    Issued(WatchRequest),
    /// The checkout watch the frontend issued for [`Effect::WatchGit`]; fed
    /// back like [`Msg::Issued`].
    GitIssued(WatchId),
    /// Start a picker request.
    Catalog(Request),
    /// A thread command or question interaction.
    Action(crate::action::Action),
    /// Completion of a session-bound action.
    ActionReply(Box<crate::action::Reply>),
    /// Start a directory operation.
    Directory(directory::Request),
    /// Receive its reply with the displayed launch project.
    DirectoryReply(Box<directory::Reply>, Option<String>),
    /// Return a picker result with the project currently displayed.
    CatalogReply(Box<Reply>, Option<String>),
}

/// What a frontend does after a [`Core::update`].
#[derive(Debug)]
pub enum Effect {
    /// Prompt delivery and recovery.
    Submission(crate::draft::SubmissionEffect),
    /// Draft work or admitted editor content.
    Draft(DraftEffect),
    Endpoint,
    Finished(Box<ThreadSummary>),
    /// A restored watch follows as a normal snapshot.
    Connected,
    /// The connection went down; `was_connected` if it had been online.
    Lost {
        error: Error,
        was_connected: bool,
    },
    /// The session cannot start at all.
    Fatal(String),
    /// The directory changed, losing `removed`.
    Directory {
        removed: Vec<ThreadId>,
    },
    /// A change on a thread or checkout watch, for the view that owns it.
    Watched(Change, crate::thread::Committed),
    Watch(ThreadId),
    Unwatch,
    Switch(String, Option<ThreadId>),
    /// Directory work and admitted results.
    DirectoryJob(directory::DirectoryEffect),
    WatchThreadFailed(Error),
    /// The checkout whose Git status is shown changed, or reported.
    Git(GitEffect),
    /// Perform a picker RPC or display its admitted result.
    Catalog(CatalogEffect),
    /// Thread commands and question changes.
    Action(crate::action::ActionEffect),
}

impl Core {
    /// Composer root for the current navigation target.
    #[must_use]
    pub fn file_root(&self, project: Option<String>) -> Option<FileRoot> {
        self.thread().map_or_else(
            || project.map(|project| FileRoot::Project { project }),
            |thread| Some(FileRoot::Thread { thread }),
        )
    }

    /// Retire a dismissed or edited transcript query.
    pub const fn cancel_search(&mut self) {
        self.searches.threads = None;
    }

    /// Retire an obsolete completion token.
    pub const fn cancel_files(&mut self) {
        self.searches.files = None;
    }

    /// Replaces the roster with a gateway reply.
    pub fn refresh_environments(&mut self, environments: Vec<Environment>) {
        self.environments = environments;
    }

    #[must_use]
    pub fn same_host(&self) -> bool {
        self.online().is_some_and(|online| online.same_host)
    }

    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        match &self.link {
            Link::Refused(reason) => Some(reason.message()),
            Link::Failed(reason) | Link::Incompatible(reason) => Some(reason),
            Link::Online(_) | Link::Connecting => None,
        }
    }

    /// Folds `msg` into the state and returns what the frontend must do.
    /// Events from a session that is no longer online are dropped here, so a
    /// frontend never sees a stale one.
    #[must_use]
    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        let target = self.target;
        let mut effects = self.fold(msg);
        self.finish_flush(&mut effects);
        if self.target != target {
            self.searches = directory::Searches::default();
            self.catalog.reset_selection();
        }
        if self.online().is_none()
            && let Some(replica) = self.replicas.get_mut(&self.owner)
        {
            replica.clear_thread_edits();
        }
        if self.live().is_none() || self.pending().is_some() {
            self.ingestion.cancel_reads();
            self.questions.loading = None;
        } else if effects.iter().any(|effect| {
            matches!(
                effect,
                Effect::Watched(
                    Change::ThreadSnapshot { .. }
                        | Change::Thread {
                            change: ThreadChange::State(_),
                            ..
                        },
                    _
                ) | Effect::WatchThreadFailed(_)
            )
        }) {
            let (questions, mut reads) = self.question_reads();
            questions.load_question(&mut reads, &mut effects);
        }
        if self.target == Target::Home {
            self.drafts.close();
        }
        self.follow_checkout(&mut effects);
        effects
    }

    /// Local draft state for the active environment.
    #[must_use]
    pub const fn drafts(&self) -> &DraftSync {
        &self.drafts
    }

    /// Park a late file in its original environment.
    pub fn parked_draft(
        &mut self,
        environment: String,
        id: DraftId,
    ) -> &mut crate::draft::DraftData {
        if self.environment() == Some(&environment) {
            self.drafts.parked_mut(id)
        } else {
            self.parked.entry(environment).or_default().parked_mut(id)
        }
    }

    fn flush(&mut self, then: AfterFlush) -> Vec<Effect> {
        self.after_flush = Some(then);
        self.drafts.flush()
    }

    fn finish_flush(&mut self, effects: &mut Vec<Effect>) {
        let Some(then) = self.after_flush.take() else {
            return;
        };
        if effects
            .iter()
            .any(|effect| matches!(effect, Effect::Draft(DraftEffect::Failed(_))))
        {
            return;
        }
        if self.drafts.dirty() {
            if self.online().is_none() && self.drafts.needs_server() {
                effects.push(Effect::Draft(DraftEffect::Failed(
                    "Offline. Reconnect to save your drafts.".into(),
                )));
            } else {
                self.after_flush = Some(then);
            }
            return;
        }
        match then {
            AfterFlush::Quit => effects.push(Effect::Draft(DraftEffect::Exit)),
            AfterFlush::Switch(environment, thread) => {
                effects.push(self.switch(environment, thread));
            }
        }
    }

    fn switch(&mut self, environment: String, thread: Option<ThreadId>) -> Effect {
        if let Owner::Named(previous) = std::mem::take(&mut self.owner) {
            self.drafts.close();
            self.parked
                .insert(previous, std::mem::take(&mut self.drafts));
        }
        *self = Self {
            drafts: self.parked.remove(&environment).unwrap_or_default(),
            parked: std::mem::take(&mut self.parked),
            owner: Owner::Named(environment.clone()),
            latest: self.latest,
            endpoint: self.endpoint.take(),
            environments: std::mem::take(&mut self.environments),
            target: thread.map_or(Target::Home, Target::Thread),
            ..Self::default()
        };
        Effect::Switch(environment, thread)
    }

    /// Whether a delivery is outstanding for the visible launch.
    #[must_use]
    pub fn launching(&self) -> bool {
        let Target::Launch(id) = self.target else {
            return false;
        };
        self.drafts
            .submission(id)
            .is_some_and(PendingSubmission::active)
    }

    /// Whether submitting retries a frozen launch instead of the visible edits.
    #[must_use]
    pub fn retry_launch(&self) -> bool {
        let Target::Launch(id) = self.target else {
            return false;
        };
        self.drafts
            .submission(id)
            .is_some_and(PendingSubmission::retryable)
    }

    /// Whether the current composer can submit, before any local file reads.
    #[must_use]
    pub fn can_submit(
        &self,
        text: &str,
        files: usize,
        launch: Option<&crate::placement::LaunchSettings>,
    ) -> bool {
        if self.retry_launch() {
            return self.online().is_some();
        }
        if self.online().is_none()
            || text.chars().count() > crate::draft::PROMPT_CHAR_LIMIT
            || (text.trim().is_empty() && files == 0)
        {
            return false;
        }
        if let Target::Thread(thread) = self.target
            && (launch.is_some() || self.drafts.open_id() != Some(DraftId::for_thread(thread)))
        {
            return false;
        }
        if let Some(id) = self.drafts.open_id()
            && let Some(pending) = self.drafts.submission(id)
        {
            return pending.retryable();
        }
        match self.target() {
            Target::Thread(_) => true,
            Target::Launch(_) | Target::Home => crate::placement::launch_harness(
                launch.and_then(|settings| settings.harness.as_deref()),
                self.catalog().harnesses(),
            )
            .is_some(),
        }
    }

    fn draft(&mut self, msg: DraftMsg) -> Vec<Effect> {
        if let DraftMsg::Local(reply) = &msg
            && let Some(parked) = self.parked.get_mut(reply.environment())
        {
            let replica = Owner::Named(reply.environment().to_owned()).replica(&self.replicas);
            return parked.update(msg, Target::Home, replica, None);
        }
        if matches!(msg, DraftMsg::Quit) {
            return self.flush(AfterFlush::Quit);
        }
        if let DraftMsg::Resume {
            project,
            fresh,
            overrides,
        } = msg
        {
            if self.target != Target::Home {
                return Vec::new();
            }
            let id = self
                .drafts
                .launches()
                .filter(|draft| draft.settings.project == project)
                .max_by_key(|draft| draft.updated_at)
                .map_or(fresh, |draft| draft.id);
            return self.launch(id, &overrides);
        }
        self.drafts.update(
            msg,
            self.target,
            self.owner.replica(&self.replicas),
            self.current_session(),
        )
    }

    fn launch(
        &mut self,
        id: DraftId,
        overrides: &crate::placement::LaunchOverrides,
    ) -> Vec<Effect> {
        let mut effects = self.leave(Target::Launch(id));
        self.drafts.present(
            self.target,
            self.owner.replica(&self.replicas),
            overrides,
            &mut effects,
        );
        effects
    }

    pub(crate) fn fold(&mut self, msg: Msg) -> Vec<Effect> {
        match msg {
            Msg::Action(action) => {
                let session = self.current_session();
                let (questions, mut reads) = self.question_reads();
                questions.action(action, session, &mut reads)
            }
            Msg::ActionReply(reply) => {
                let session = self.current_session();
                let (questions, mut reads) = self.question_reads();
                questions.action_reply(*reply, session, &mut reads)
            }
            Msg::Directory(request) => directory::Job::issue(self, request),
            Msg::DirectoryReply(reply, project) => reply.apply(self, project),
            Msg::Draft(msg) => self.draft(*msg),
            Msg::Submission(msg) => msg.apply(self),
            Msg::Catalog(request) => self.request_catalog(request),
            Msg::CatalogReply(reply, project) => self.catalog_reply(*reply, project.as_deref()),
            Msg::Retry => {
                self.link = Link::Connecting;
                Vec::new()
            }
            Msg::Switch(environment, thread) if self.environment() != Some(&environment) => {
                self.flush(AfterFlush::Switch(environment, thread))
            }
            Msg::Switch(_, None) => Vec::new(),
            Msg::Parent => self.parent(),
            Msg::Back | Msg::Forward => self.travel(&msg),
            Msg::Switch(_, Some(thread)) | Msg::Open(thread) => {
                if self.thread() == Some(thread) {
                    return self.read(thread);
                }
                if let Some(current) = self.thread() {
                    self.back.push(current);
                }
                self.forward.clear();
                self.watch(thread)
            }
            Msg::Focus(thread) => self.read(thread),
            Msg::Issued(request) => {
                self.watch = Watch::Installing {
                    request,
                    previous: self.live(),
                };
                Vec::new()
            }
            Msg::GitIssued(issued) => {
                if let GitWatch::On { request, .. } = &mut self.git {
                    *request = Some(issued);
                }
                Vec::new()
            }
            Msg::Home => self.leave(Target::Home),
            Msg::Launch(id) => self.launch(id, &crate::placement::LaunchOverrides::default()),
            Msg::Session(event) => self.session(*event),
        }
    }

    fn parent(&mut self) -> Vec<Effect> {
        let Some(summary) = self.thread().and_then(|id| self.workspace().summary(id)) else {
            return Vec::new();
        };
        let Some(parent) = summary.parent else {
            return Vec::new();
        };
        self.fold(summary.parent_environment.as_ref().map_or_else(
            || Msg::Open(parent),
            |env| Msg::Switch(env.clone(), Some(parent)),
        ))
    }

    /// Pending forms and answer claims.
    #[must_use]
    pub const fn questions(&self) -> &crate::action::Questions {
        &self.questions
    }

    /// Seed the question deck for a headless scene.
    pub fn set_questions(&mut self, requests: &[viz_protocol::RunRequest]) {
        self.questions.install(requests);
    }

    /// Committed history and live tail of the installed watch.
    #[must_use]
    pub const fn transcript(&self) -> &viz_transcript::Transcript {
        &self.ingestion.transcript
    }

    /// Access the installed fold for live deltas and scene setup.
    pub const fn transcript_mut(&mut self) -> &mut viz_transcript::Transcript {
        &mut self.ingestion.transcript
    }

    /// The outstanding viewport read.
    #[must_use]
    pub fn history_request(&self) -> Option<viz_protocol::EntryAnchor> {
        self.ingestion.pending()
    }

    /// Whether a download has been claimed for this entry.
    #[must_use]
    pub fn hydrating(&self, entry: viz_protocol::EntryId) -> bool {
        self.ingestion.hydrations.contains_key(&entry)
    }

    /// Small partial rows eligible for automatic loading.
    #[must_use]
    pub fn partials(&self) -> Vec<viz_protocol::EntryId> {
        self.transcript()
            .partial_entries()
            .filter_map(|(id, size)| {
                (size <= viz_protocol::limits::AUTO_HYDRATE_ENTRY_BYTES).then_some(id)
            })
            .collect()
    }

    /// Bind a demand or reply to the selected live watch.
    pub fn reads(&mut self) -> crate::thread::Reads<'_> {
        self.question_reads().1
    }

    fn question_reads(&mut self) -> (&mut crate::action::Questions, crate::thread::Reads<'_>) {
        let stream = self
            .online()
            .zip(self.live())
            .filter(|(_, watch)| Some(watch.thread) == self.thread())
            .map(|(online, watch)| (online.session, watch));
        (
            &mut self.questions,
            crate::thread::Reads {
                stream,
                ingestion: &mut self.ingestion,
            },
        )
    }

    /// The requested destination. A frontend can keep displaying the live
    /// predecessor until the pending baseline arrives.
    #[must_use]
    pub const fn target(&self) -> Target {
        self.target
    }

    #[must_use]
    pub const fn thread(&self) -> Option<ThreadId> {
        match self.target {
            Target::Thread(id) => Some(id),
            Target::Launch(_) | Target::Home => None,
        }
    }

    #[must_use]
    pub fn live_id(&self) -> Option<WatchId> {
        self.live().map(|watch| watch.id)
    }

    #[must_use]
    pub fn live(&self) -> Option<WatchRequest> {
        self.online()?;
        match self.watch {
            Watch::Live(watch) => Some(watch),
            Watch::Installing { previous, .. } => previous,
            Watch::Off => None,
        }
    }

    #[must_use]
    pub const fn pending(&self) -> Option<WatchRequest> {
        match self.watch {
            Watch::Installing { request, .. } => Some(request),
            Watch::Off | Watch::Live(_) => None,
        }
    }

    /// Launch options and in-flight picker requests.
    #[must_use]
    pub const fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Install a connection baseline, releasing outstanding picker requests.
    pub fn replace_catalog(&mut self, harnesses: Vec<viz_protocol::Harness>) {
        self.catalog = Catalog::from(harnesses);
    }

    fn catalog_reply(&mut self, reply: Reply, project: Option<&str>) -> Vec<Effect> {
        self.catalog
            .finish(self.current_session(), reply, project)
            .map(Effect::Catalog)
            .into_iter()
            .collect()
    }

    fn request_catalog(&mut self, request: Request) -> Vec<Effect> {
        let Some(session) = self.current_session() else {
            return vec![Effect::Catalog(CatalogEffect::Failed(
                request,
                Error::Closed("Offline".into()),
            ))];
        };
        vec![Effect::Catalog(self.catalog.start(session, request))]
    }

    /// The checkout the target thread works in, when its project is a Git
    /// repository.
    fn checkout(&self) -> Option<Checkout> {
        let thread = self.thread()?;
        let summary = self.workspace().summary(thread)?;
        let project = self.workspace().project(summary.project.as_deref()?)?;
        if !project.head.is_git() {
            return None;
        }
        let cwd = self
            .cwd
            .as_ref()
            .filter(|(id, _)| *id == thread)
            .map(|(_, cwd)| cwd.as_str())
            .or_else(|| summary.worktree.as_ref().map(|tree| tree.path.as_str()))
            .unwrap_or(&project.path);
        Some(Checkout {
            thread,
            cwd: cwd.to_owned(),
        })
    }

    /// Moves the Git watch to the checkout to follow, if that changed.
    fn follow_checkout(&mut self, effects: &mut Vec<Effect>) {
        if self.online().is_none() {
            return;
        }
        let wanted = self.checkout();
        if wanted.as_ref() == self.git.checkout() {
            return;
        }
        self.catalog.reset_selection();
        if let Some(checkout) = wanted {
            effects.push(Effect::Git(GitEffect::Watch(checkout.thread)));
            self.git = GitWatch::On {
                checkout,
                request: None,
            };
        } else {
            if matches!(self.git, GitWatch::On { .. }) {
                effects.push(Effect::Git(GitEffect::Unwatch));
            }
            self.git = GitWatch::Off;
        }
    }

    fn travel(&mut self, direction: &Msg) -> Vec<Effect> {
        let current = self.thread();
        let (from, to) = if matches!(direction, Msg::Back) {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        while let Some(next) = from.pop() {
            if Some(next) != current && self.owner.replica(&self.replicas).summary(next).is_some() {
                to.extend(current);
                return self.watch(next);
            }
        }
        Vec::new()
    }

    fn read(&mut self, thread: ThreadId) -> Vec<Effect> {
        if self.online().is_some()
            && self
                .workspace()
                .summary(thread)
                .is_some_and(|summary| summary.lifecycle.unread)
        {
            directory::Job::issue(
                self,
                directory::Request::Triage(
                    TriageThread {
                        thread,
                        action: TriageAction::MarkRead,
                    },
                    0,
                ),
            )
        } else {
            Vec::new()
        }
    }

    fn watch(&mut self, thread: ThreadId) -> Vec<Effect> {
        self.target = Target::Thread(thread);
        vec![Effect::Watch(thread)]
    }

    fn leave(&mut self, target: Target) -> Vec<Effect> {
        let watching = self.thread().is_some();
        self.target = target;
        self.ingestion = crate::thread::Ingestion::default();
        self.set_questions(&[]);
        self.watch = Watch::Off;
        if watching {
            vec![Effect::Unwatch]
        } else {
            Vec::new()
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive match over SessionEvent keeps each event's fold in one place"
    )]
    fn session(&mut self, event: SessionEvent) -> Vec<Effect> {
        match event {
            SessionEvent::Endpoint(endpoint) => {
                self.endpoint = Some(endpoint);
                vec![Effect::Endpoint]
            }
            SessionEvent::Fatal(detail) => {
                self.link = Link::Failed(detail.clone());
                vec![Effect::Fatal(detail)]
            }
            SessionEvent::Disconnected {
                error,
                was_connected,
            } => {
                if was_connected && self.online().is_none() {
                    return Vec::new();
                }
                self.link = if matches!(error, Error::Protocol { .. }) {
                    Link::Incompatible(crate::report(&error))
                } else if let Error::Refused(reason) = &error
                    && error.is_permanent()
                {
                    Link::Refused(*reason)
                } else {
                    Link::Failed(crate::report(&error))
                };
                vec![Effect::Lost {
                    error,
                    was_connected,
                }]
            }
            SessionEvent::Connected {
                session,
                hello,
                same_host,
                environments,
                mut workspace,
                thread,
                harnesses,
            } => {
                if self.latest.is_some_and(|latest| session.0 <= latest.0)
                    || self
                        .environment()
                        .is_some_and(|wanted| wanted != hello.environment)
                {
                    return Vec::new();
                }
                let initial = self.latest.is_none()
                    && self.environment().is_none()
                    && self.target == Target::Home;
                self.questions = crate::action::Questions::default();
                self.latest = Some(session);
                self.owner = Owner::Named(hello.environment.clone());
                let mut effects = Vec::new();
                self.drafts.load_launches(&hello.environment, &mut effects);
                self.link = Link::Online(Online {
                    session,
                    environment: hello.environment,
                    version: hello.version,
                    same_host,
                });
                if let Some(roster) = environments {
                    self.refresh_environments(roster);
                }
                for summary in &workspace.state.threads {
                    self.finished(summary, &mut effects);
                }
                workspace.state.projects.sort_unstable_by(|left, right| {
                    left.name.cmp(&right.name).then(left.path.cmp(&right.path))
                });
                let previous = std::mem::replace(
                    self.workspace_mut(),
                    WorkspaceReplica::from_snapshot(workspace.seq, workspace.state),
                );
                let received_baseline = thread.is_some();
                let thread = thread.filter(|baseline| {
                    let request = WatchRequest::new(baseline.request, baseline.thread);
                    if initial
                        || (self.thread() == Some(request.thread)
                            && self.pending().or_else(|| self.live()) == Some(request))
                    {
                        self.watch = Watch::Live(request);
                        self.target = Target::Thread(request.thread);
                        effects.extend(self.read(request.thread));
                        true
                    } else {
                        false
                    }
                });
                if thread.is_none()
                    && let Some(id) = self.thread()
                {
                    if self.workspace().summary(id).is_some()
                        && (self.pending().is_some() || received_baseline)
                    {
                        self.watch = Watch::Off;
                        effects.extend(self.watch(id));
                    } else {
                        effects.extend(self.leave(Target::Home));
                    }
                }
                self.replace_catalog(harnesses);

                effects.push(Effect::Connected);
                self.drafts.connected(
                    session,
                    self.owner.replica(&self.replicas),
                    &previous,
                    &mut effects,
                );
                if let Some(baseline) = thread {
                    effects.push(self.watched(Change::ThreadSnapshot {
                        request: baseline.request,
                        thread: baseline.thread,
                        state: baseline.state,
                    }));
                }
                effects
            }
            SessionEvent::Change { session, change } if self.is_current(session) => {
                self.change(change)
            }
            SessionEvent::WatchThreadFailed {
                session,
                request,
                thread,
                previous,
                error,
            } if self.is_current(session)
                && self.pending() == Some(WatchRequest::new(request, thread)) =>
            {
                let mut effects = vec![Effect::WatchThreadFailed(error)];
                match previous.filter(|old| self.workspace().summary(old.thread).is_some()) {
                    Some(old) if self.live() == Some(old) => {
                        self.watch = Watch::Live(old);
                        self.target = Target::Thread(old.thread);
                    }
                    Some(old) if old.thread != thread => {
                        self.watch = Watch::Off;
                        effects.extend(self.watch(old.thread));
                    }
                    _ => effects.extend(self.leave(Target::Home)),
                }
                effects
            }
            SessionEvent::WatchGitFailed {
                session,
                request,
                thread,
                error,
            } if self.is_current(session) && self.git.follows(request, thread) => {
                let GitWatch::On { checkout, .. } = std::mem::take(&mut self.git) else {
                    return Vec::new();
                };
                self.git = GitWatch::Failed(checkout);
                // The session keeps its previous checkout watch when a
                // replacement fails; nothing shows it, so release it.
                let mut effects = vec![Effect::Git(GitEffect::Unwatch)];
                if !matches!(
                    error,
                    Error::Rpc {
                        git_failure: Some(GitFailure::NotRepository),
                        ..
                    }
                ) {
                    effects.push(Effect::Git(GitEffect::Failed(error)));
                }
                effects
            }
            SessionEvent::Change { .. }
            | SessionEvent::WatchThreadFailed { .. }
            | SessionEvent::WatchGitFailed { .. } => Vec::new(),
        }
    }

    fn finished(&self, thread: &ThreadSummary, effects: &mut Vec<Effect>) {
        if thread.parent.is_none()
            && thread.status != ThreadStatus::Working
            && self
                .workspace()
                .summary(thread.id)
                .is_some_and(|old| old.status == ThreadStatus::Working)
        {
            effects.push(Effect::Finished(Box::new(thread.clone())));
        }
    }

    fn watched(&mut self, change: Change) -> Effect {
        let committed = match &change {
            Change::ThreadSnapshot { state, .. } => {
                self.questions.loading = None;
                self.questions.install(&[]);
                self.questions.install(&state.state.requests);
                self.ingestion
                    .baseline(&state.page, state.state.live.as_ref())
            }
            Change::Thread {
                change: ThreadChange::State(state),
                ..
            } => {
                self.questions.install(&state.requests);
                crate::thread::Committed::default()
            }
            Change::Thread {
                change: ThreadChange::Upsert(entries),
                ..
            } => self.ingestion.append(entries),
            Change::Workspace { .. }
            | Change::Harnesses(_)
            | Change::Git { .. }
            | Change::Thread { .. } => crate::thread::Committed::default(),
        };
        Effect::Watched(change, committed)
    }

    fn change(&mut self, change: Change) -> Vec<Effect> {
        match change {
            Change::Workspace { seq, changes } => self.directory(seq, changes),
            Change::Harnesses(harnesses) => {
                self.catalog.replace_harnesses(harnesses.clone());
                vec![self.watched(Change::Harnesses(harnesses))]
            }
            Change::ThreadSnapshot {
                request, thread, ..
            } => {
                let answer = WatchRequest::new(request, thread);
                if self.pending() != Some(answer) {
                    return Vec::new();
                }
                self.watch = Watch::Live(answer);
                if let Change::ThreadSnapshot { state, .. } = &change {
                    self.cwd = Some((thread, state.state.cwd.clone()));
                }
                let mut effects = self.read(thread);
                effects.push(self.watched(change));
                effects
            }
            Change::Thread {
                request, thread, ..
            } if self.live() != Some(WatchRequest::new(request, thread)) => Vec::new(),
            Change::Thread {
                thread,
                change: ThreadChange::State(ref state),
                ..
            } => {
                self.cwd = Some((thread, state.cwd.clone()));
                vec![self.watched(change)]
            }
            Change::Thread { .. } => vec![self.watched(change)],
            Change::Git {
                request,
                thread,
                status,
            } => {
                if self.git.follows(request, thread) {
                    vec![Effect::Git(GitEffect::Status(status))]
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn fallback(&mut self, thread: ThreadId) -> Vec<Effect> {
        if self.thread() != Some(thread) {
            return Vec::new();
        }
        let parent = self
            .workspace()
            .summary(thread)
            .and_then(|old| self.owner.local_parent(old));
        self.follow_parent(parent)
    }

    fn follow_parent(&mut self, parent: Option<ThreadId>) -> Vec<Effect> {
        match parent.filter(|id| self.workspace().summary(*id).is_some()) {
            Some(id) => self.watch(id),
            None => self.leave(Target::Home),
        }
    }

    fn directory(&mut self, seq: u64, changes: Vec<WorkspaceChange>) -> Vec<Effect> {
        if seq <= self.workspace().rev() {
            return Vec::new();
        }
        let mut effects = Vec::new();
        let mut removed = Vec::new();
        let mut fallback = None;
        for change in changes {
            if let WorkspaceChange::ThreadRemoved { thread } = &change {
                if self.thread() == Some(*thread) {
                    fallback = self
                        .workspace()
                        .summary(*thread)
                        .and_then(|old| self.owner.local_parent(old));
                }
                removed.push(*thread);
            } else if let WorkspaceChange::ThreadUpsert { thread } = &change {
                self.finished(thread, &mut effects);
            }
            self.workspace_mut().apply_change(change);
        }
        self.workspace_mut().advance_rev(seq);
        removed.retain(|id| self.workspace().summary(*id).is_none());
        if self.live().is_some_and(|old| removed.contains(&old.thread)) {
            self.watch = self
                .pending()
                .map_or(Watch::Off, |request| Watch::Installing {
                    request,
                    previous: None,
                });
        }
        if self.thread().is_some_and(|id| removed.contains(&id)) {
            effects.extend(self.follow_parent(fallback));
        }
        self.drafts
            .follow(self.owner.replica(&self.replicas), &removed, &mut effects);
        effects.push(Effect::Directory { removed });
        effects
    }

    #[must_use]
    pub fn is_current(&self, session: SessionId) -> bool {
        self.current_session() == Some(session)
    }

    pub(crate) fn current_session(&self) -> Option<SessionId> {
        self.online().map(|online| online.session)
    }

    /// The server endpoint, once the session resolved it.
    #[must_use]
    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    #[must_use]
    pub const fn link(&self) -> &Link {
        &self.link
    }

    /// The live session, when online.
    #[must_use]
    pub const fn online(&self) -> Option<&Online> {
        match &self.link {
            Link::Online(online) => Some(online),
            Link::Connecting | Link::Refused(_) | Link::Incompatible(_) | Link::Failed(_) => None,
        }
    }

    /// The environment the frontend shows: the one it switched to, else the
    /// one serving it.
    #[must_use]
    pub fn environment(&self) -> Option<&str> {
        self.owner.name()
    }

    /// Owner of the selected workspace.
    #[must_use]
    pub const fn owner(&self) -> &Owner {
        &self.owner
    }

    /// Every environment the server knows.
    #[must_use]
    pub fn environments(&self) -> &[Environment] {
        &self.environments
    }

    /// The directory of the environment shown.
    #[must_use]
    pub fn workspace(&self) -> &WorkspaceReplica {
        self.owner.replica(&self.replicas)
    }

    /// The directory, for the optimistic edits a frontend overlays on it.
    pub fn workspace_mut(&mut self) -> &mut WorkspaceReplica {
        self.replicas.entry(self.owner.clone()).or_default()
    }

    /// Owners with a directory baseline.
    pub fn owners(&self) -> impl Iterator<Item = &Owner> {
        self.replicas.keys()
    }

    /// All summaries tagged by their execution owner.
    pub fn threads(&self) -> impl Iterator<Item = (&Owner, &ThreadSummary)> {
        self.replicas
            .iter()
            .flat_map(|(owner, replica)| replica.threads().map(move |thread| (owner, thread)))
    }

    /// Registered projects tagged by owner.
    pub fn projects(&self) -> impl Iterator<Item = (&Owner, &viz_protocol::Project)> {
        self.replicas
            .iter()
            .flat_map(|(owner, replica)| replica.projects().map(move |project| (owner, project)))
    }

    /// Directory for a particular owner.
    #[must_use]
    pub fn replica(&self, owner: &Owner) -> &WorkspaceReplica {
        owner.replica(&self.replicas)
    }

    /// Visible parent, resolved on the delegating server.
    #[must_use]
    pub fn nesting_parent(
        &self,
        owner: &Owner,
        thread: &ThreadSummary,
    ) -> Option<(&Owner, &ThreadSummary)> {
        let id = thread.parent?;
        let origin = thread.parent_environment.clone().map(Owner::Named);
        let (owner, replica) = self
            .replicas
            .get_key_value(origin.as_ref().unwrap_or(owner))?;
        Some((
            owner,
            replica
                .summary(id)
                .filter(|parent| !parent.lifecycle.archived)?,
        ))
    }

    /// Nested children stand alone when the query excludes their parent.
    #[must_use]
    pub fn list_threads(&self, query: ThreadQuery<'_>) -> Vec<(&Owner, &ThreadSummary)> {
        let mut threads: Vec<_> = self
            .threads()
            .filter(|&(owner, thread)| {
                query.accepts(owner, thread, self)
                    && ((owner == self.owner() && query.stands_alone(thread))
                        || !self
                            .nesting_parent(owner, thread)
                            .is_some_and(|(origin, parent)| query.accepts(origin, parent, self)))
            })
            .collect();
        match query {
            ThreadQuery::Triage { .. } => threads.sort_by_key(|(_, thread)| thread.triage_order()),
            ThreadQuery::Resume { here, .. } => {
                let mut latest = HashMap::new();
                for &(owner, thread) in &threads {
                    let time = latest
                        .entry((owner, thread.project.as_deref()))
                        .or_insert(thread.updated_at);
                    *time = (*time).max(thread.updated_at);
                }
                threads.sort_by_key(|&(owner, thread)| {
                    let project = (owner, thread.project.as_deref());
                    (
                        Reverse(here.is_some() && project == (self.owner(), here)),
                        Reverse(latest.get(&project).copied()),
                        project,
                        Reverse(thread.updated_at),
                    )
                });
            }
        }
        threads
    }

    /// Children of the selected owner's thread.
    pub fn children(&self, parent: ThreadId) -> impl Iterator<Item = (&Owner, &ThreadSummary)> {
        self.threads().filter(move |&(owner, child)| {
            child.parent == Some(parent)
                && !child.lifecycle.archived
                && child.parent_environment.as_deref().map_or_else(
                    || owner == self.owner(),
                    |name| Some(name) == self.environment(),
                )
        })
    }

    /// Combines the origin's delivery records with ordinary children.
    /// A pending or unreachable delivery remains visible without an open
    /// target.
    #[must_use]
    pub fn subagents(&self, parent: ThreadId) -> Vec<Subagent<'_>> {
        let mut seen = HashSet::new();
        let mut rows: Vec<_> = self
            .workspace()
            .delegated()
            .iter()
            .filter(|child| child.parent == parent)
            .map(|child| {
                let owner = Owner::Named(child.environment.clone());
                seen.insert((child.environment.as_str(), child.id));
                let summary = child
                    .open_thread()
                    .and_then(|id| self.replica(&owner).summary(id));
                let title = summary
                    .map(|summary| summary.title.as_str())
                    .filter(|title| !title.is_empty())
                    .unwrap_or(child.title.as_str());
                Subagent {
                    target: (owner, child.id),
                    title,
                    summary,
                    delivery: Some(child),
                    can_open: child.started && child.reachable,
                }
            })
            .collect();
        rows.extend(
            self.children(parent)
                .filter(|&(owner, child)| {
                    owner
                        .name()
                        .is_none_or(|name| !seen.contains(&(name, child.id)))
                })
                .map(|(owner, child)| Subagent {
                    target: (owner.clone(), child.id),
                    title: if child.title.is_empty() {
                        "New thread"
                    } else {
                        &child.title
                    },
                    summary: Some(child),
                    delivery: None,
                    can_open: true,
                }),
        );
        rows
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use viz_protocol::{
        Entry, EntryAnchor, EntryData, EntryId, EntryPage, EnvironmentId, Hello, PROTOCOL_VERSION,
        Project, ProjectId, Prompt, PromptCause, Snapshot, WatchGeneration, WorkspaceSnapshot,
    };

    use super::*;
    use crate::{
        ConnectedThread,
        thread::Paging::{Scrollback, Viewport},
    };

    fn project(key: u8) -> Project {
        Project {
            id: ProjectId::from_u128(key.into()),
            name: key.to_string(),
            path: format!("/{key}"),
            head: viz_protocol::CheckoutHead::default(),
        }
    }

    fn baseline(session: SessionId, environment: &str, project: Project) -> SessionEvent {
        SessionEvent::Connected {
            session,
            hello: Hello {
                protocol: PROTOCOL_VERSION,
                version: "test".into(),
                environment: environment.into(),
                environment_id: EnvironmentId::from_u128(1),
                host: "test".parse().expect("valid host"),
                harnesses: Vec::new(),
                bots: Vec::new(),
            },
            same_host: true,
            environments: None,
            harnesses: Vec::new(),
            workspace: Snapshot {
                stream: WatchGeneration(1),
                seq: 1,
                state: WorkspaceSnapshot {
                    projects: vec![project],
                    threads: Vec::new(),
                    draft_summaries: Vec::new(),
                    delegated: Vec::new(),
                },
            },
            thread: None,
        }
    }

    proptest! {
        #[test]
        fn session_directory(steps in prop::collection::vec((0..9u8,0..8u8),1..100)) {
            let mut core = Core::default();
            core.refresh_environments(vec![Environment {
                id: "local".into(),
                url: None,
                status: viz_protocol::EnvironmentStatus::Local,
            }]);
            simulate(core, steps);
        }

        #[test]
        fn replacement_stream(steps in prop::collection::vec((0..10u8, any::<usize>()), 1..80)) {
            navigate(steps);
        }

        #[test]
        fn git_follows_the_shown_checkout(
            steps in prop::collection::vec((0..10u8, any::<usize>()), 1..80),
        ) {
            follow_checkouts(steps);
        }
    }

    proptest! {
        #[test]
        fn committed_history_survives_reordered_reads(
            split in 3u128..12, tail in 1u128..8,
            revisions in prop::collection::vec((1u64..30, any::<bool>()), 1..12),
        ) {
            history_reads(split, tail, &revisions);
        }
    }

    fn row(key: u128, rev: u64) -> Entry {
        Entry {
            id: EntryId::from_u128(key),
            rev,
            full: Some(100),
            reactions: vec![],
            data: EntryData::Prompt {
                prompt: Prompt::new(key.to_string()),
                cause: PromptCause::User,
            },
        }
    }

    fn page(range: std::ops::Range<u128>) -> EntryPage {
        EntryPage {
            entries: range.map(|key| row(key, 0)).collect(),
            before: None,
            after: None,
        }
    }

    fn history_reads(split: u128, tail: u128, revisions: &[(u64, bool)]) {
        let thread = ThreadId::from_u128(1);
        let entry = EntryId::from_u128(split);
        let mut core = Core::default();
        let handle = crate::SessionHandle::detached();
        let mut watch = WatchRequest::new(handle.watch_thread(thread), thread);
        let mut late = Vec::new();
        let end = split + tail;
        let body = |rev| Some((rev, row(split, rev).data));
        for (step, session) in [SessionId(1), SessionId(1), SessionId(2)]
            .into_iter()
            .enumerate()
        {
            let event = if step == 1 {
                watch = WatchRequest::new(handle.watch_thread(thread), thread);
                assert!(core.update(Msg::Issued(watch)).is_empty());
                reply(session, watch, None, Ok(()))
            } else {
                restore(session, Some(watch))
            };
            assert!(!core.update(Msg::Session(Box::new(event))).is_empty());
            let mut baseline = page(split..end);
            baseline.before = Some(entry);
            core.ingestion.baseline(&baseline, None);
            let mut reads = core.reads();
            let old = reads
                .request_page(thread, EntryAnchor::Before { entry })
                .unwrap();
            let download = reads.request_entry(thread, entry, None).unwrap();
            for &(request, stale) in &late {
                assert!(
                    reads
                        .page(request, Ok(page(1..split)), Scrollback)
                        .is_none()
                );
                assert!(reads.finish_entry(stale, None, body(0)).is_none());
            }
            assert_eq!(core.transcript().items.len(), tail as usize);
            assert_eq!(core.partials().len(), tail as usize);
            late.push((old, download));
        }
        let (displaced, download) = late.pop().unwrap();
        let mut reads = core.reads();
        let around = EntryAnchor::Around {
            entry: EntryId::from_u128(1),
        };
        let search = reads.request_page(thread, around).unwrap();
        let (newest, latest) = revise_history(&mut core, watch, split, revisions, download);
        let mut reads = core.reads();
        let current = reads.request_entry(thread, entry, None).unwrap_or(latest);
        assert!(reads.finish_entry(download, None, body(0)).is_none());
        assert!(reads.finish_entry(current, None, body(newest)).is_some());
        assert!(reads.finish_entry(current, None, None).is_none());
        assert_eq!(core.partials().len(), tail as usize - 1);
        check_history(&mut core, search, displaced, split..end, newest);
    }

    fn revise_history(
        core: &mut Core,
        watch: WatchRequest,
        split: u128,
        revisions: &[(u64, bool)],
        download: crate::thread::Hydration,
    ) -> (u64, crate::thread::Hydration) {
        let mut newest = 0;
        let mut stale = download;
        for &(rev, deliver) in revisions {
            newest = newest.max(rev);
            let entries = vec![row(1, rev), row(2, rev), row(split, rev)];
            let change = Change::Thread {
                thread: watch.thread,
                request: watch.id,
                change: ThreadChange::Upsert(entries),
            };
            let event = SessionEvent::Change {
                session: SessionId(2),
                change,
            };
            assert!(!core.update(Msg::Session(Box::new(event))).is_empty());
            if deliver
                && let Some(read) =
                    core.reads()
                        .request_entry(watch.thread, EntryId::from_u128(split), None)
            {
                assert!(
                    core.reads()
                        .finish_entry(stale, None, Some((0, row(split, 0).data)))
                        .is_none()
                );
                stale = read;
            }
        }
        (newest, stale)
    }

    fn check_history(
        core: &mut Core,
        search: crate::thread::Read<EntryAnchor>,
        displaced: crate::thread::Read<EntryAnchor>,
        tail: std::ops::Range<u128>,
        newest: u64,
    ) {
        use crate::thread::Installed;
        let id = EntryId::from_u128;
        let split = tail.start;
        let thread = core.thread().unwrap();
        let mut reads = core.reads();
        let Some(Ok(Installed::Around(_, mut window, _))) =
            reads.page(search, Ok(page(1..split)), Viewport(None))
        else {
            panic!("missing window")
        };
        let after = EntryAnchor::After {
            entry: id(split - 1),
        };
        let later = reads.request_page(thread, after).unwrap();
        assert!(matches!(
            reads.page(later, Ok(page(tail.clone())), Viewport(Some(&mut window))),
            Some(Ok(Installed::Later(_)))
        ));
        let older = reads
            .request_page(thread, EntryAnchor::Before { entry: id(split) })
            .unwrap();
        for stale in [search, displaced, later] {
            assert!(reads.page(stale, Ok(page(1..split)), Scrollback).is_none());
        }
        let mut middle = page(2..split);
        middle.before = Some(id(2));
        assert!(matches!(
            reads.page(older, Ok(middle), Scrollback),
            Some(Ok(Installed::Earlier))
        ));
        let first = reads
            .request_page(thread, EntryAnchor::Before { entry: id(2) })
            .unwrap();
        assert!(matches!(
            reads.page(first, Ok(page(1..2)), Scrollback),
            Some(Ok(Installed::Earlier))
        ));
        assert!(reads.page(older, Ok(page(1..split)), Scrollback).is_none());
        for transcript in [&*window, core.transcript()] {
            assert_eq!(transcript.items.len(), (tail.end - 1) as usize);
            for key in 1..tail.end {
                let expected = if key <= 2 || key == split { newest } else { 0 };
                assert_eq!(transcript.entry_revision(id(key)), Some(expected));
            }
        }
    }

    pub fn snapshot() -> Box<viz_protocol::ThreadSnapshot> {
        use viz_protocol::{AttachmentCapabilities, ThreadSnapshot, ThreadState};
        Box::new(ThreadSnapshot {
            page: EntryPage {
                entries: Vec::new(),
                before: None,
                after: None,
            },
            state: ThreadState {
                status: ThreadStatus::Idle,
                harness: "claude".into(),
                project: None,
                worktree: None,
                cwd: String::new(),
                additional_directories: Vec::new(),
                options: Vec::new(),
                commands: Vec::new(),
                attachments: AttachmentCapabilities {
                    images: true,
                    audio: false,
                },
                can_fork: false,
                subagents: Vec::new(),
                background: Vec::new(),
                cancellable: Vec::new(),
                live: None,
                usage: None,
                requests: Vec::new(),
                requests_next: None,
                setup_failure: None,
            },
        })
    }

    pub fn reply(
        session: SessionId,
        answer: WatchRequest,
        previous: Option<WatchRequest>,
        outcome: Result<(), Error>,
    ) -> SessionEvent {
        let WatchRequest {
            id: request,
            thread,
        } = answer;
        match outcome {
            Ok(()) => SessionEvent::Change {
                session,
                change: Change::ThreadSnapshot {
                    request,
                    thread,
                    state: snapshot(),
                },
            },
            Err(error) => SessionEvent::WatchThreadFailed {
                session,
                request,
                thread,
                previous,
                error,
            },
        }
    }

    pub fn restore(session: SessionId, installed: Option<WatchRequest>) -> SessionEvent {
        use crate::workspace::tests::thread;
        let mut event = baseline(session, "local", project(0));
        if let SessionEvent::Connected {
            workspace,
            thread: restored,
            ..
        } = &mut event
        {
            let mut child = thread(2, "child");
            child.parent = Some(ThreadId::from_u128(1));
            workspace.state.threads = vec![thread(1, "parent"), child];
            *restored = installed.map(|old| ConnectedThread {
                thread: old.thread,
                request: old.id,
                state: snapshot(),
            });
        }
        event
    }

    #[derive(Default)]
    struct Navigation {
        core: Core,
        requests: Vec<WatchRequest>,
        wanted: Option<ThreadId>,
        latest: Option<WatchRequest>,
        installed: Option<WatchRequest>,
        session: SessionId,
    }

    impl Navigation {
        fn answer(&mut self, key: usize, outcome: Result<(), Error>) -> Option<Msg> {
            let answer = self.requests[key % self.requests.len()];
            let success = outcome.is_ok();
            let event = reply(self.session, answer, self.installed, outcome);
            if self.latest != Some(answer) || self.core.online().is_none() {
                ignored(&mut self.core, event);
                return None;
            }
            self.latest = None;
            if success {
                self.installed = Some(answer);
            }
            self.wanted = self.installed.map(|old| old.thread);
            Some(Msg::Session(Box::new(event)))
        }

        fn step(&mut self, step: u8, key: usize) -> Option<Msg> {
            let parent = ThreadId::from_u128(1);
            let child = ThreadId::from_u128(2);
            let id = if matches!(step, 1 | 7) { child } else { parent };
            Some(match step {
                0..=2 if self.core.workspace().summary(id).is_some() => {
                    self.wanted = Some(id);
                    Msg::Open(id)
                }
                3 => {
                    self.wanted = None;
                    self.latest = None;
                    self.installed = None;
                    Msg::Home
                }
                4 if !self.requests.is_empty() => return self.answer(key, Ok(())),
                5 if !self.requests.is_empty() => {
                    return self.answer(key, Err(Error::Closed("denied".into())));
                }
                6 | 7 if self.core.online().is_some() => {
                    if self.wanted == Some(id) {
                        self.wanted = (id == child
                            && self.core.workspace().summary(parent).is_some())
                        .then_some(parent);
                        self.latest = None;
                    }
                    self.installed = self
                        .installed
                        .filter(|old| self.wanted.is_some() && old.thread != id);
                    Msg::Session(Box::new(SessionEvent::Change {
                        session: self.session,
                        change: Change::Workspace {
                            seq: self.core.workspace().rev() + 1,
                            changes: vec![WorkspaceChange::ThreadRemoved { thread: id }],
                        },
                    }))
                }
                8 => {
                    let online = self.core.online().map(|live| live.session);
                    disconnect(&mut self.core, online);
                    assert!(self.core.live().is_none());
                    return None;
                }
                9 => {
                    self.session.0 += 1;
                    self.installed = self.latest.take().or(self.installed);
                    Msg::Session(Box::new(restore(self.session, self.installed)))
                }
                _ => return None,
            })
        }
    }

    fn navigate(steps: Vec<(u8, usize)>) {
        let handle = crate::SessionHandle::detached();
        let mut sim = Navigation::default();
        // Always try a late success and failure for A1 after A1 → B → A2.
        for (step, key) in [(9, 0), (0, 0), (1, 0), (0, 0), (4, 0), (5, 0)]
            .into_iter()
            .chain(steps)
        {
            let Some(msg) = sim.step(step, key) else {
                continue;
            };
            for effect in sim.core.update(msg) {
                if let Effect::Watch(thread) = effect {
                    assert_eq!(Some(thread), sim.wanted);
                    let request = WatchRequest::new(handle.watch_thread(thread), thread);
                    sim.requests.push(request);
                    sim.latest = Some(request);
                    assert!(sim.core.update(Msg::Issued(request)).is_empty());
                }
            }
            assert_eq!(sim.core.thread(), sim.wanted);
            assert_eq!(sim.core.pending(), sim.latest);
            if sim.core.online().is_some() {
                assert_eq!(sim.core.live(), sim.installed);
                assert_eq!(
                    sim.latest.or(sim.installed).map(|watch| watch.thread),
                    sim.wanted
                );
            }
        }
    }

    fn ignored(core: &mut Core, event: SessionEvent) {
        let before = format!("{core:?}");
        assert!(core.update(Msg::Session(Box::new(event))).is_empty());
        assert_eq!(format!("{core:?}"), before);
    }

    fn batch(session: SessionId, seq: u64, remove: String, item: Project) -> SessionEvent {
        SessionEvent::Change {
            session,
            change: Change::Workspace {
                seq,
                changes: vec![
                    WorkspaceChange::ProjectRemoved { project: remove },
                    WorkspaceChange::ProjectUpsert {
                        project: Box::new(item),
                    },
                ],
            },
        }
    }

    fn simulate(mut core: Core, steps: Vec<(u8, u8)>) {
        let mut directory = BTreeSet::new();
        let mut environment = "local";
        let mut generation = 0;
        let mut online = None;
        let mut revision = 0;
        for (step, key) in steps {
            let item = project(key);
            match step {
                0 | 1 => {
                    generation += 1;
                    let session = SessionId(generation);
                    online = Some(session);
                    directory = BTreeSet::from([item.path.clone()]);
                    revision = 1;
                    let event = baseline(session, environment, item);
                    let effects = core.update(Msg::Session(Box::new(event)));
                    assert!(matches!(effects.last(), Some(Effect::Connected)));
                    assert_eq!(core.environment(), Some(environment));
                }
                2 => disconnect(&mut core, online.take()),
                3 => {
                    let old = environment;
                    environment = if old == "local" { "peer" } else { "local" };
                    online = None;
                    directory.clear();
                    revision = 0;
                    let effects = core.update(Msg::Switch(environment.into(), None));
                    assert!(matches!(effects.as_slice(), [Effect::Switch(..)]));
                    ignored(&mut core, baseline(SessionId(generation + 1), old, item));
                }
                4 if generation > 1 => ignored(
                    &mut core,
                    baseline(SessionId(generation - 1), environment, item),
                ),
                _ => {
                    let session = SessionId(if step >= 7 {
                        generation.saturating_sub(1)
                    } else {
                        generation
                    });
                    let remove = project(key / 2).path;
                    if online == Some(session) {
                        directory.remove(&remove);
                        directory.insert(item.path.clone());
                        revision += 1;
                        let event = batch(session, revision, remove, item);
                        assert!(matches!(
                            core.update(Msg::Session(Box::new(event))).as_slice(),
                            [Effect::Directory { .. }]
                        ));
                    } else {
                        ignored(&mut core, batch(session, revision + 1, remove, item));
                        stale_watches(&mut core, session);
                    }
                }
            }
            assert_eq!(core.environments()[0].id, "local");
            check(&core, online, revision, &directory);
        }
    }

    fn stale_watches(core: &mut Core, session: SessionId) {
        let request = WatchId::default();
        let thread = ThreadId::from_u128(1);
        let old = WatchRequest::new(request, thread);
        ignored(
            core,
            reply(session, old, None, Err(Error::Closed("old watch".into()))),
        );
        ignored(
            core,
            SessionEvent::WatchGitFailed {
                session,
                request,
                thread,
                error: Error::Closed("old watch".into()),
            },
        );
    }

    pub fn disconnect(core: &mut Core, online: Option<SessionId>) {
        let lost = || SessionEvent::Disconnected {
            error: Error::Closed("lost".into()),
            was_connected: true,
        };
        if online.is_some() {
            assert!(matches!(
                core.update(Msg::Session(Box::new(lost()))).as_slice(),
                [Effect::Lost {
                    was_connected: true,
                    ..
                }]
            ));
        }
        ignored(core, lost());
    }

    fn check(core: &Core, online: Option<SessionId>, revision: u64, directory: &BTreeSet<String>) {
        assert_eq!(core.online().map(|live| live.session), online);
        assert_eq!(core.workspace().rev(), revision);
        let actual = core
            .workspace()
            .projects()
            .map(|project| project.path.clone())
            .collect::<BTreeSet<_>>();
        assert_eq!(&actual, directory);
    }

    /// A workspace with a Git project and a plain folder: thread 1 works in
    /// the repository, thread 2 in a worktree of it, thread 3 in the folder.
    pub fn checkouts(session: SessionId) -> SessionEvent {
        use crate::workspace::tests::thread;
        let mut event = baseline(session, "local", project(0));
        if let SessionEvent::Connected { workspace, .. } = &mut event {
            let mut repository = project(1);
            repository.head = viz_protocol::CheckoutHead::Git { branch: None };
            let mut folder = project(2);
            folder.head = viz_protocol::CheckoutHead::Directory;
            let mut main = thread(1, "main");
            main.project = Some(repository.path.clone());
            let mut tree = thread(2, "tree");
            tree.project = Some(repository.path.clone());
            tree.worktree = Some(viz_protocol::ThreadWorktree {
                path: "/1-tree".into(),
                head: viz_protocol::CheckoutHead::Git { branch: None },
            });
            let mut plain = thread(3, "plain");
            plain.project = Some(folder.path.clone());
            workspace.state.projects = vec![repository, folder];
            workspace.state.threads = vec![main, tree, plain];
        }
        event
    }

    /// A frontend driving [`Core`]'s Git watch, with late answers to any
    /// watch it ever issued.
    #[derive(Default)]
    struct Frontend {
        core: Core,
        session: SessionId,
        threads: Vec<WatchRequest>,
        gits: Vec<WatchRequest>,
        /// The checkout watch the frontend holds: issued and not released.
        held: Option<WatchRequest>,
        /// The shown checkout when its watch last failed.
        failed: Option<Checkout>,
    }

    impl Frontend {
        fn step(&mut self, step: u8, key: usize) -> Option<(Msg, Option<WatchRequest>)> {
            let thread = ThreadId::from_u128(u128::try_from(key % 3).expect("small") + 1);
            let session = self.session;
            let event = |event| Some((Msg::Session(Box::new(event)), None));
            match step {
                0..=2 => Some((Msg::Open(thread), None)),
                3 => Some((Msg::Home, None)),
                4 if !self.threads.is_empty() => {
                    let answer = self.threads[key % self.threads.len()];
                    let mut state = snapshot();
                    state.state.cwd = ["/1", "/1/sub"][key % 2].into();
                    event(SessionEvent::Change {
                        session,
                        change: Change::ThreadSnapshot {
                            request: answer.id,
                            thread: answer.thread,
                            state,
                        },
                    })
                }
                5 | 6 if !self.gits.is_empty() => {
                    let answer = self.gits[key % self.gits.len()];
                    let event = if step == 5 {
                        SessionEvent::Change {
                            session,
                            change: Change::Git {
                                request: answer.id,
                                thread: answer.thread,
                                status: GitObservation::Stopped,
                            },
                        }
                    } else {
                        SessionEvent::WatchGitFailed {
                            session,
                            request: answer.id,
                            thread: answer.thread,
                            error: Error::Closed("denied".into()),
                        }
                    };
                    Some((Msg::Session(Box::new(event)), Some(answer)))
                }
                7 => {
                    let online = self.core.online().map(|live| live.session);
                    disconnect(&mut self.core, online);
                    None
                }
                8 => {
                    self.session.0 += 1;
                    event(checkouts(self.session))
                }
                9 if self.core.online().is_some() => event(SessionEvent::Change {
                    session,
                    change: Change::Workspace {
                        seq: self.core.workspace().rev() + 1,
                        changes: vec![WorkspaceChange::ThreadRemoved { thread }],
                    },
                }),
                _ => None,
            }
        }

        /// Performs `effect`, returning whether it moved the Git watch.
        /// `answered` is the watch the folded message answered, and `held`
        /// the watch held before it.
        fn perform(
            &mut self,
            handle: &crate::SessionHandle,
            effect: Effect,
            held: Option<WatchRequest>,
            answered: Option<WatchRequest>,
        ) -> bool {
            let Effect::Git(git) = effect else {
                if let Effect::Watch(thread) = effect {
                    let request = WatchRequest::new(handle.watch_thread(thread), thread);
                    self.threads.push(request);
                    assert!(self.core.update(Msg::Issued(request)).is_empty());
                }
                return false;
            };
            match git {
                GitEffect::Watch(thread) => {
                    assert!(
                        self.failed.is_none() || self.failed != self.core.checkout(),
                        "a checkout whose watch failed was watched again"
                    );
                    let request = WatchRequest::new(handle.watch_git(thread), thread);
                    self.gits.push(request);
                    self.held = Some(request);
                    assert!(self.core.update(Msg::GitIssued(request.id)).is_empty());
                    true
                }
                GitEffect::Unwatch => {
                    self.held = None;
                    true
                }
                GitEffect::Status(_) | GitEffect::Failed(_) => {
                    assert!(
                        answered.is_some() && answered == held,
                        "a Git answer to {answered:?} reached the frontend holding {held:?}"
                    );
                    if matches!(git, GitEffect::Failed(_)) {
                        self.failed = self.core.checkout();
                    }
                    false
                }
            }
        }
    }

    /// Whatever order watches are answered, reconnected and removed in, the
    /// one checkout watch a frontend holds is the shown thread's Git
    /// checkout, a status reaches it only from that watch, and a checkout
    /// whose watch failed is not watched again until the checkout changes.
    fn follow_checkouts(steps: Vec<(u8, usize)>) {
        let handle = crate::SessionHandle::detached();
        let mut frontend = Frontend::default();
        for (step, key) in [(8, 0), (0, 0)].into_iter().chain(steps) {
            let Some((msg, answered)) = frontend.step(step, key) else {
                continue;
            };
            let held = frontend.held;
            let mut moved = false;
            for effect in frontend.core.update(msg) {
                moved |= frontend.perform(&handle, effect, held, answered);
            }
            if frontend.core.online().is_none() {
                assert!(!moved, "the Git watch moved while offline");
                continue;
            }
            let shown = frontend.core.checkout();
            if frontend.failed != shown {
                frontend.failed = None;
            }
            match &frontend.core.git {
                GitWatch::Failed(failed) => {
                    assert_eq!(frontend.held, None, "a failed checkout is still watched");
                    assert_eq!(shown.as_ref(), Some(failed));
                }
                GitWatch::On { checkout, request } => {
                    assert_eq!(shown.as_ref(), Some(checkout));
                    assert_eq!(frontend.held.map(|held| held.id), *request);
                    assert_eq!(frontend.held.map(|held| held.thread), Some(checkout.thread));
                }
                GitWatch::Off => {
                    assert_eq!(shown, None, "the shown checkout is not watched");
                    assert_eq!(frontend.held, None, "a checkout no one shows is watched");
                }
            }
        }
    }
}
