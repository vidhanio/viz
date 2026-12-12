//! The client state every frontend shares.
//!
//! A frontend feeds [`Core::update`] its messages in order and acts on the
//! effects it returns. The core reads no clock, filesystem or socket, so a
//! sequence of messages always folds to the same state.

use viz_protocol::{Environment, Harness, ThreadId, ThreadStatus, ThreadSummary, WorkspaceChange};

use crate::{
    Error, SessionId,
    session::{Change, ConnectedThread, SessionEvent, WatchId},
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
    /// The frontend switched to `environment`; the session redials it.
    Switch(String),
}

/// What a frontend does after a [`Core::update`].
#[derive(Debug)]
pub enum Effect {
    Endpoint,
    Finished(Box<ThreadSummary>),
    /// A new session is online with fresh baselines. `thread` is the
    /// baseline of the thread its watch restored, if that thread exists.
    Connected {
        harnesses: Vec<Harness>,
        thread: Option<ConnectedThread>,
    },
    /// The connection went down; `was_connected` if it had been online.
    Lost {
        error: Error,
        was_connected: bool,
    },
    /// The session cannot start at all.
    Fatal(String),
    /// The directory changed, losing `removed`.
    Directory {
        removed: Vec<Removed>,
    },
    /// A change on a thread or checkout watch, for the view that owns it.
    Watched(Change),
    /// A thread watch failed; `previous` is the watch kept in its place.
    WatchThreadFailed {
        request: WatchId,
        thread: ThreadId,
        previous: Option<ThreadId>,
        error: Error,
    },
    /// A checkout watch failed.
    WatchGitFailed {
        request: WatchId,
        thread: ThreadId,
        error: Error,
    },
    /// The server's harness list changed; list harnesses again.
    Harnesses,
}

#[derive(Debug)]
pub struct Removed {
    pub thread: ThreadId,
    pub parent: Option<ThreadId>,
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
            Msg::Switch(environment) => {
                self.wanted = Some(environment);
                self.link = Link::Connecting;
                self.workspace = WorkspaceReplica::default();
                self.environments.clear();
                Vec::new()
            }
            Msg::Session(event) => self.session(*event),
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
                effects.push(Effect::Connected { harnesses, thread });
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
            } if self.is_current(session) => vec![Effect::WatchThreadFailed {
                request,
                thread,
                previous,
                error,
            }],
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
            watched @ (Change::ThreadSnapshot { .. }
            | Change::Thread { .. }
            | Change::Git { .. }) => vec![Effect::Watched(watched)],
        }
    }

    fn directory(&mut self, seq: u64, changes: Vec<WorkspaceChange>) -> Vec<Effect> {
        let mut effects = Vec::new();
        let mut removed = Vec::new();
        for change in changes {
            if let WorkspaceChange::ThreadRemoved { thread } = &change {
                let parent = self
                    .workspace
                    .summary(*thread)
                    .and_then(|old| WorkspaceReplica::local_parent(old, self.environment()));
                removed.push(Removed {
                    thread: *thread,
                    parent,
                });
            } else if let WorkspaceChange::ThreadUpsert { thread } = &change {
                self.finished(thread, &mut effects);
            }
            self.workspace.apply_change(change);
        }
        self.workspace.advance_rev(seq);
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
                        [Effect::Connected { .. }]
                    ));
                }
                2 => disconnect(&mut core, online.take()),
                3 => {
                    let old = environment;
                    environment = if old == "local" { "peer" } else { "local" };
                    online = None;
                    directory.clear();
                    revision = 0;
                    assert!(core.update(Msg::Switch(environment.into())).is_empty());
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
        let error = || Error::Closed("old watch".into());
        ignored(
            core,
            SessionEvent::WatchThreadFailed {
                session,
                request,
                thread,
                previous: None,
                error: error(),
            },
        );
        ignored(
            core,
            SessionEvent::WatchGitFailed {
                session,
                request,
                thread,
                error: error(),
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
