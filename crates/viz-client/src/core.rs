//! The client state every frontend shares.
//!
//! A frontend feeds [`Core::update`] its messages in order and acts on the
//! effects it returns. The core reads no clock, filesystem or socket, so a
//! sequence of messages always folds to the same state.

use viz_protocol::{
    DraftId, Environment, Harness, ThreadId, ThreadStatus, ThreadSummary, TriageAction,
    TriageThread, WorkspaceChange,
};

use crate::{
    Error, SessionId,
    session::{Change, SessionEvent, WatchId, WatchRequest},
    workspace::WorkspaceReplica,
};

/// What a frontend knows of its server, folded from [`Msg`]s.
#[derive(Debug, Default)]
pub struct Core {
    endpoint: Option<String>,
    link: Link,
    latest: Option<SessionId>,
    /// The environment the frontend switched to, if any. A baseline from
    /// another environment comes from a connection made before the switch.
    wanted: Option<String>,
    environments: Vec<Environment>,
    workspace: WorkspaceReplica,
    target: Target,
    watch: Watch,
    back: Vec<ThreadId>,
    forward: Vec<ThreadId>,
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
}

/// What a frontend does after a [`Core::update`].
#[derive(Debug)]
pub enum Effect {
    Endpoint,
    Finished(Box<ThreadSummary>),
    /// A restored watch follows as a normal snapshot.
    Connected(Vec<Harness>),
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
    Watched(Change),
    Watch(ThreadId),
    Unwatch,
    Switch(String, Option<ThreadId>),
    MarkRead(TriageThread),
    WatchThreadFailed(Error),
    /// A checkout watch failed.
    WatchGitFailed {
        request: WatchId,
        thread: ThreadId,
        error: Error,
    },
    /// The server's harness list changed; list harnesses again.
    Harnesses,
}

impl Core {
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
            Link::Failed(reason) | Link::Incompatible(reason) => Some(reason),
            Link::Online(_) | Link::Connecting => None,
        }
    }

    /// Folds `msg` into the state and returns what the frontend must do.
    /// Events from a session that is no longer online are dropped here, so a
    /// frontend never sees a stale one.
    #[must_use]
    pub fn update(&mut self, msg: Msg) -> Vec<Effect> {
        match msg {
            Msg::Retry => {
                self.link = Link::Connecting;
                Vec::new()
            }
            Msg::Switch(environment, thread) if self.environment() != Some(&environment) => {
                *self = Self {
                    wanted: Some(environment.clone()),
                    latest: self.latest,
                    endpoint: self.endpoint.take(),
                    target: thread.map_or(Target::Home, Target::Thread),
                    ..Self::default()
                };
                vec![Effect::Switch(environment, thread)]
            }
            Msg::Switch(_, None) => Vec::new(),
            Msg::Parent => {
                let Some(summary) = self.thread().and_then(|id| self.workspace.summary(id)) else {
                    return Vec::new();
                };
                let Some(parent) = summary.parent else {
                    return Vec::new();
                };
                self.update(summary.parent_environment.as_ref().map_or_else(
                    || Msg::Open(parent),
                    |env| Msg::Switch(env.clone(), Some(parent)),
                ))
            }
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
            Msg::Home => self.leave(Target::Home),
            Msg::Launch(id) => self.leave(Target::Launch(id)),
            Msg::Session(event) => self.session(*event),
        }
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

    fn travel(&mut self, direction: &Msg) -> Vec<Effect> {
        let current = self.thread();
        let (from, to) = if matches!(direction, Msg::Back) {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        while let Some(next) = from.pop() {
            if Some(next) != current && self.workspace.summary(next).is_some() {
                to.extend(current);
                return self.watch(next);
            }
        }
        Vec::new()
    }

    fn read(&self, thread: ThreadId) -> Vec<Effect> {
        if self.online().is_some()
            && self
                .workspace
                .summary(thread)
                .is_some_and(|summary| summary.lifecycle.unread)
        {
            vec![Effect::MarkRead(TriageThread {
                thread,
                action: TriageAction::MarkRead,
            })]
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
                        .wanted
                        .as_ref()
                        .is_some_and(|wanted| *wanted != hello.environment)
                {
                    return Vec::new();
                }
                let initial =
                    self.latest.is_none() && self.wanted.is_none() && self.target == Target::Home;
                self.latest = Some(session);
                self.wanted.get_or_insert_with(|| hello.environment.clone());
                self.link = Link::Online(Online {
                    session,
                    environment: hello.environment,
                    version: hello.version,
                    same_host,
                });
                self.environments = environments;
                let mut effects = Vec::new();
                for summary in &workspace.state.threads {
                    self.finished(summary, &mut effects);
                }
                workspace.state.projects.sort_unstable_by(|left, right| {
                    left.name.cmp(&right.name).then(left.path.cmp(&right.path))
                });
                self.workspace = WorkspaceReplica::from_snapshot(workspace.seq, workspace.state);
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
                    if self.workspace.summary(id).is_some()
                        && (self.pending().is_some() || received_baseline)
                    {
                        self.watch = Watch::Off;
                        effects.extend(self.watch(id));
                    } else {
                        effects.extend(self.leave(Target::Home));
                    }
                }
                effects.push(Effect::Connected(harnesses));
                if let Some(baseline) = thread {
                    effects.push(Effect::Watched(Change::ThreadSnapshot {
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
                match previous.filter(|old| self.workspace.summary(old.thread).is_some()) {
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
            } if self.is_current(session) => vec![Effect::WatchGitFailed {
                request,
                thread,
                error,
            }],
            SessionEvent::Change { .. }
            | SessionEvent::WatchThreadFailed { .. }
            | SessionEvent::WatchGitFailed { .. } => Vec::new(),
        }
    }

    fn finished(&self, thread: &ThreadSummary, effects: &mut Vec<Effect>) {
        if thread.parent.is_none()
            && thread.status != ThreadStatus::Working
            && self
                .workspace
                .summary(thread.id)
                .is_some_and(|old| old.status == ThreadStatus::Working)
        {
            effects.push(Effect::Finished(Box::new(thread.clone())));
        }
    }

    fn change(&mut self, change: Change) -> Vec<Effect> {
        match change {
            Change::Workspace { seq, changes } => self.directory(seq, changes),
            Change::Harnesses => vec![Effect::Harnesses],
            Change::ThreadSnapshot {
                request, thread, ..
            } => {
                let answer = WatchRequest::new(request, thread);
                if self.pending() != Some(answer) {
                    return Vec::new();
                }
                self.watch = Watch::Live(answer);
                let mut effects = self.read(thread);
                effects.push(Effect::Watched(change));
                effects
            }
            Change::Thread {
                request, thread, ..
            } if self.live() != Some(WatchRequest::new(request, thread)) => Vec::new(),
            Change::Thread { .. } | Change::Git { .. } => vec![Effect::Watched(change)],
        }
    }

    fn directory(&mut self, seq: u64, changes: Vec<WorkspaceChange>) -> Vec<Effect> {
        let mut effects = Vec::new();
        let mut removed = Vec::new();
        let mut fallback = None;
        for change in changes {
            if let WorkspaceChange::ThreadRemoved { thread } = &change {
                if self.thread() == Some(*thread) {
                    fallback = self
                        .workspace
                        .summary(*thread)
                        .and_then(|old| WorkspaceReplica::local_parent(old, self.environment()));
                }
                removed.push(*thread);
            } else if let WorkspaceChange::ThreadUpsert { thread } = &change {
                self.finished(thread, &mut effects);
            }
            self.workspace.apply_change(change);
        }
        self.workspace.advance_rev(seq);
        removed.retain(|id| self.workspace.summary(*id).is_none());
        if self.live().is_some_and(|old| removed.contains(&old.thread)) {
            self.watch = self
                .pending()
                .map_or(Watch::Off, |request| Watch::Installing {
                    request,
                    previous: None,
                });
        }
        if self.thread().is_some_and(|id| removed.contains(&id)) {
            let next = fallback.filter(|id| self.workspace.summary(*id).is_some());
            effects.extend(match next {
                Some(id) => self.watch(id),
                None => self.leave(Target::Home),
            });
        }
        effects.push(Effect::Directory { removed });
        effects
    }

    #[must_use]
    pub fn is_current(&self, session: SessionId) -> bool {
        self.online()
            .is_some_and(|online| online.session == session)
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
            Link::Connecting | Link::Incompatible(_) | Link::Failed(_) => None,
        }
    }

    /// The environment the frontend shows: the one it switched to, else the
    /// one serving it.
    #[must_use]
    pub fn environment(&self) -> Option<&str> {
        self.wanted.as_deref()
    }

    /// Every environment the server knows.
    #[must_use]
    pub fn environments(&self) -> &[Environment] {
        &self.environments
    }

    /// The directory of the environment shown.
    #[must_use]
    pub const fn workspace(&self) -> &WorkspaceReplica {
        &self.workspace
    }

    /// The directory, for the optimistic edits a frontend overlays on it.
    pub const fn workspace_mut(&mut self) -> &mut WorkspaceReplica {
        &mut self.workspace
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use viz_protocol::{
        Hello, PROTOCOL_VERSION, Project, ProjectId, Snapshot, WatchGeneration, WorkspaceSnapshot,
    };

    use super::*;
    use crate::ConnectedThread;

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
                host: "test".parse().expect("valid host"),
            },
            same_host: true,
            environments: Vec::new(),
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
            simulate(steps);
        }

        #[test]
        fn replacement_stream(steps in prop::collection::vec((0..10u8, any::<usize>()), 1..80)) {
            navigate(steps);
        }
    }

    fn snapshot() -> Box<viz_protocol::ThreadSnapshot> {
        use viz_protocol::{AttachmentCapabilities, EntryPage, ThreadSnapshot, ThreadState};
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

    fn reply(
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

    fn restore(session: SessionId, installed: Option<WatchRequest>) -> SessionEvent {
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
                0..=2 if self.core.workspace.summary(id).is_some() => {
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
                            && self.core.workspace.summary(parent).is_some())
                        .then_some(parent);
                        self.latest = None;
                    }
                    self.installed = self
                        .installed
                        .filter(|old| self.wanted.is_some() && old.thread != id);
                    Msg::Session(Box::new(SessionEvent::Change {
                        session: self.session,
                        change: Change::Workspace {
                            seq: self.core.workspace.rev() + 1,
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

    fn simulate(steps: Vec<(u8, u8)>) {
        let mut core = Core::default();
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
                    assert!(matches!(
                        core.update(Msg::Session(Box::new(event))).as_slice(),
                        [Effect::Connected(_)]
                    ));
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

    fn disconnect(core: &mut Core, online: Option<SessionId>) {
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
}
