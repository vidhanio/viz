//! Pure connection and subscription transitions for viz clients.
//!
//! Transport work is represented by commands. A subscription's identity
//! changes on replacement, so an old socket frame or reply can never advance
//! its successor's sequence. A new baseline is requested at most once for
//! each broken sequence.

mod async_slot;
pub mod codec;
mod draft;
mod overlay;
mod revisions;
mod scope;
mod submission;
mod thread_window;
mod ticket;
pub use async_slot::AsyncSlot;
pub use codec::{DraftAttachment, DraftData, DraftPill, PillRef, RefId};
pub use draft::{DraftWrite, DraftWrites, stage_prompt_attachments, thread_draft, write_draft};
pub use overlay::{Overlay, PendingEdit};
pub use revisions::{EntryRevisions, PendingHistory, RevisionWindow};
pub use scope::{SessionId, ThreadWatch, WatchPhase};
pub use submission::{
    AttachmentTarget, Submission, SubmissionKey, SubmissionOutcome, fingerprint, submission_id,
};
pub(crate) use thread_window::ThreadReplay;
pub use ticket::Ticket;
use viz_protocol::{
    Delta, GitSnapshot, GitStatus, JournalCursor, Notification, Snapshot, StreamId, ThreadChange,
    ThreadId, ThreadSnapshot, Unwatch, UnwatchGit, Watch, WatchGit, WatchWorkspace,
    WorkspaceChange, WorkspaceSnapshot,
};

use crate::Error;

/// A transport operation emitted by the core.
#[derive(Debug, Clone)]
pub(crate) enum Command {
    WatchWorkspace(WatchWorkspace),
    WatchThread { request: Watch, recovery: bool },
    UnwatchThread(Unwatch),
    WatchGit { request: WatchGit, recovery: bool },
    UnwatchGit(UnwatchGit),
}

/// Input to a client session. Notifications and replies are scoped to the
/// current connection by the driver before delivery.
#[derive(Debug)]
pub(crate) enum Event {
    Disconnected,
    WatchWorkspace,
    WatchThread(ThreadId),
    /// Re-establishes the selected thread after a lost sequence without a user
    /// selection. A missing thread is reported as removed instead of fatal.
    RecoverThread(ThreadId),
    WatchGit(ThreadId),
    /// Re-establishes the checkout watch after a lost sequence. A missing
    /// thread is reported as removed instead of fatal.
    RecoverGit(ThreadId),
    UnwatchThread,
    WatchWorkspaceFailed(StreamId),
    WatchThreadFailed(StreamId),
    WatchGitFailed(StreamId),
    UnwatchGit,
    /// The server no longer has the watched thread; its subscription is gone.
    ThreadRemoved(ThreadId),
    WorkspaceSnapshot(Snapshot<WorkspaceSnapshot>),
    ThreadSnapshot(Box<Snapshot<ThreadSnapshot>>),
    GitSnapshot(GitSnapshot),
    Notification(Notification),
}

/// A queued recovery tied to the subscription stream that requested it.
///
/// The active watch can change before the recovery is applied, so the stream
/// identity is rechecked immediately before converting it into an [`Event`].
#[derive(Debug)]
pub(crate) enum Deferred {
    Workspace(StreamId),
    Thread { thread: ThreadId, stream: StreamId },
    Checkout { thread: ThreadId, stream: StreamId },
    Harnesses,
}

impl Deferred {
    pub(crate) fn is_current(&self, core: &Core) -> bool {
        match self {
            Self::Workspace(stream) => {
                core.workspace
                    .is_some_and(|cursor| cursor.stream == *stream)
                    && core.pending_workspace.is_none()
            }
            Self::Thread { thread, stream } => core
                .thread
                .is_some_and(|(active, cursor)| active == *thread && cursor.stream == *stream),
            Self::Checkout { thread, stream } => core
                .git
                .is_some_and(|(active, cursor)| active == *thread && cursor.stream == *stream),
            Self::Harnesses => true,
        }
    }

    pub(crate) const fn into_event(self) -> Event {
        match self {
            Self::Workspace(_) => Event::WatchWorkspace,
            Self::Thread { thread, .. } => Event::RecoverThread(thread),
            Self::Checkout { thread, .. } => Event::RecoverGit(thread),
            Self::Harnesses => {
                Event::Notification(Notification::HarnessesChanged(viz_protocol::Empty {}))
            }
        }
    }
}

/// Accepted state changes for clients using their own application event loop.
#[derive(Debug)]
pub enum Change {
    WorkspaceSnapshot(Snapshot<WorkspaceSnapshot>),
    Workspace {
        seq: u64,
        changes: Vec<WorkspaceChange>,
    },
    ThreadSnapshot {
        thread: ThreadId,
        state: Box<ThreadSnapshot>,
    },
    Thread {
        thread: ThreadId,
        change: ThreadChange,
    },
    /// The watched thread was deleted while its subscription was recovering.
    ThreadRemoved {
        thread: ThreadId,
    },
    Git {
        thread: ThreadId,
        status: Option<GitStatus>,
    },
    Harnesses,
}

/// One transition's transport work and domain changes.
#[derive(Debug, Default)]
pub(crate) struct Transition {
    pub command: Option<Command>,
    pub change: Option<Change>,
}

impl From<Command> for Transition {
    fn from(command: Command) -> Self {
        Self {
            command: Some(command),
            change: None,
        }
    }
}

impl From<Change> for Transition {
    fn from(change: Change) -> Self {
        Self {
            command: None,
            change: Some(change),
        }
    }
}

/// Connection and accepted live data. Selection and application presentation
/// can be layered over this session state.
/// Status shared by I/O clients that present connection failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected { version: String },
    Incompatible(String),
    Error(String),
}

impl From<&Error> for Status {
    fn from(error: &Error) -> Self {
        if matches!(error, Error::Protocol { .. }) {
            Self::Incompatible(crate::report(&error))
        } else {
            Self::Error(crate::report(&error))
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Cursor {
    stream: StreamId,
    seq: Option<u64>,
}

impl Cursor {
    fn accept_snapshot<T>(&mut self, snapshot: &Snapshot<T>) -> bool {
        if self.stream != snapshot.stream || self.seq.is_some() {
            return false;
        }
        self.seq = Some(snapshot.seq);
        true
    }

    fn delta<T>(&mut self, delta: &Delta<T>, invalidate: bool) -> Acceptance {
        if self.stream != delta.stream {
            return Acceptance::Ignore;
        }
        let Some(current) = self.seq else {
            return Acceptance::Ignore;
        };
        if invalidate || delta.base != current || delta.seq <= current {
            return Acceptance::Resync;
        }
        self.seq = Some(delta.seq);
        Acceptance::Apply
    }
}

enum Acceptance {
    Ignore,
    Apply,
    Resync,
}

fn begin_watch(
    current: &mut Option<(ThreadId, Cursor)>,
    previous: &mut Option<(ThreadId, Cursor)>,
    thread: ThreadId,
    cursor: Cursor,
) {
    if let Some(active) = current.filter(|(_, cursor)| cursor.seq.is_some()) {
        *previous = Some(active);
    }
    *current = Some((thread, cursor));
}

fn rollback_watch(
    current: &mut Option<(ThreadId, Cursor)>,
    previous: &mut Option<(ThreadId, Cursor)>,
    stream: StreamId,
) {
    if current.is_some_and(|(_, cursor)| cursor.stream == stream && cursor.seq.is_none()) {
        *current = previous.take();
    }
}

fn take_watch(
    current: &mut Option<(ThreadId, Cursor)>,
    previous: &mut Option<(ThreadId, Cursor)>,
) -> Option<ThreadId> {
    let release = current
        .take()
        .filter(|(_, cursor)| cursor.seq.is_some())
        .or_else(|| previous.take());
    *previous = None;
    release.map(|(thread, _)| thread)
}

/// A disconnected replica checkpoint for rebuilding transport watches.
#[derive(Debug, Default)]
pub struct Recovery {
    pub(crate) workspace: Option<(JournalCursor, crate::workspace::WorkspaceReplica)>,
    pub(crate) thread: Option<(ThreadId, JournalCursor, viz_protocol::ThreadState)>,
}

impl Recovery {
    pub(crate) fn install_directory(
        &mut self,
        cursor: JournalCursor,
        state: crate::workspace::WorkspaceReplica,
    ) {
        self.workspace = Some((cursor, state));
    }

    pub(crate) fn install_thread(
        &mut self,
        thread: ThreadId,
        cursor: JournalCursor,
        state: &viz_protocol::ThreadState,
    ) {
        self.thread = Some((thread, cursor, state.clone()));
        if let Some((_, _, state)) = &mut self.thread {
            state.live = None;
        }
    }

    fn directory_delta(&mut self, seq: u64, changes: &[WorkspaceChange]) {
        if let Some((cursor, workspace)) = &mut self.workspace {
            cursor.seq = seq;
            workspace.apply_batch(seq, changes.iter().cloned());
        }
    }

    fn thread_delta(&mut self, thread: ThreadId, seq: u64, change: &ThreadChange) {
        if let Some((id, cursor, state)) = &mut self.thread
            && *id == thread
        {
            cursor.seq = seq;
            if let ThreadChange::State(next) = change {
                state.clone_from(next);
            }
        }
    }
}

/// Tracks subscription identity and sequence within a live connection.
#[derive(Debug, Default)]
pub(crate) struct Core {
    pub(crate) recovery: Recovery,
    ticket: Ticket,
    workspace: Option<Cursor>,
    pending_workspace: Option<Cursor>,
    thread: Option<(ThreadId, Cursor)>,
    previous_thread: Option<(ThreadId, Cursor)>,
    git: Option<(ThreadId, Cursor)>,
    previous_git: Option<(ThreadId, Cursor)>,
}

impl Core {
    /// Applies one input and returns its effects.
    pub fn apply(&mut self, event: Event) -> Transition {
        match event {
            Event::Disconnected => {
                *self = Self {
                    ticket: self.ticket,
                    recovery: std::mem::take(&mut self.recovery),
                    ..Self::default()
                }
            }
            Event::WatchWorkspace => {
                let cursor = self.cursor();
                self.pending_workspace = Some(cursor);
                return Command::WatchWorkspace(WatchWorkspace {
                    stream: cursor.stream,
                    since: self.recovery.workspace.as_ref().map(|(cursor, _)| *cursor),
                    next: false,
                })
                .into();
            }
            Event::WatchThread(thread) => return self.watch_thread(thread, false),
            Event::RecoverThread(thread) => return self.watch_thread(thread, true),
            Event::WatchGit(thread) => return self.watch_git(thread, false),
            Event::RecoverGit(thread) => return self.watch_git(thread, true),
            Event::WatchWorkspaceFailed(stream) => {
                if self
                    .pending_workspace
                    .is_some_and(|cursor| cursor.stream == stream)
                {
                    self.pending_workspace = None;
                }
            }
            Event::WatchThreadFailed(stream) => {
                rollback_watch(&mut self.thread, &mut self.previous_thread, stream);
            }
            Event::WatchGitFailed(stream) => {
                rollback_watch(&mut self.git, &mut self.previous_git, stream);
            }
            Event::ThreadRemoved(thread) => {
                self.recovery.thread = self
                    .recovery
                    .thread
                    .take()
                    .filter(|(id, _, _)| *id != thread);
                self.thread = self.thread.filter(|(id, _)| *id != thread);
                self.previous_thread = self.previous_thread.filter(|(id, _)| *id != thread);
                self.git = self.git.filter(|(id, _)| *id != thread);
                self.previous_git = self.previous_git.filter(|(id, _)| *id != thread);
                return Change::ThreadRemoved { thread }.into();
            }
            Event::UnwatchThread => {
                self.recovery.thread = None;
                if let Some(thread) = take_watch(&mut self.thread, &mut self.previous_thread) {
                    return Command::UnwatchThread(Unwatch { thread }).into();
                }
            }
            Event::UnwatchGit => {
                if let Some(thread) = take_watch(&mut self.git, &mut self.previous_git) {
                    return Command::UnwatchGit(UnwatchGit { thread }).into();
                }
            }
            Event::WorkspaceSnapshot(snapshot) => {
                if self
                    .pending_workspace
                    .as_mut()
                    .is_some_and(|cursor| cursor.accept_snapshot(&snapshot))
                {
                    self.workspace = self.pending_workspace.take();
                    return Change::WorkspaceSnapshot(snapshot).into();
                }
            }
            Event::ThreadSnapshot(snapshot) => return self.thread_snapshot(*snapshot),
            Event::GitSnapshot(snapshot) => return self.git_snapshot(snapshot),
            Event::Notification(notification) => return self.notification(notification),
        }
        Transition::default()
    }

    fn watch_thread(&mut self, thread: ThreadId, recovery: bool) -> Transition {
        let cursor = self.cursor();
        begin_watch(&mut self.thread, &mut self.previous_thread, thread, cursor);
        Command::WatchThread {
            request: Watch {
                thread,
                stream: cursor.stream,
                since: self
                    .recovery
                    .thread
                    .as_ref()
                    .filter(|(id, _, _)| *id == thread)
                    .map(|(_, cursor, _)| *cursor),
            },
            recovery,
        }
        .into()
    }

    fn watch_git(&mut self, thread: ThreadId, recovery: bool) -> Transition {
        let cursor = self.cursor();
        begin_watch(&mut self.git, &mut self.previous_git, thread, cursor);
        Command::WatchGit {
            request: WatchGit {
                thread,
                stream: cursor.stream,
            },
            recovery,
        }
        .into()
    }

    fn git_snapshot(&mut self, snapshot: GitSnapshot) -> Transition {
        let Some((thread, cursor)) = self.git.as_mut() else {
            return Transition::default();
        };
        if !cursor.accept_snapshot(&snapshot) {
            return Transition::default();
        }
        let thread = *thread;
        let release = self
            .previous_git
            .take()
            .filter(|(old, _)| *old != thread)
            .map(|(old, _)| Command::UnwatchGit(UnwatchGit { thread: old }));
        Transition {
            command: release,
            change: Some(Change::Git {
                thread,
                status: snapshot.state,
            }),
        }
    }

    fn thread_snapshot(&mut self, snapshot: Snapshot<ThreadSnapshot>) -> Transition {
        let Some((thread, cursor)) = self.thread.as_mut() else {
            return Transition::default();
        };
        if !cursor.accept_snapshot(&snapshot) {
            return Transition::default();
        }
        let thread = *thread;
        let release = self
            .previous_thread
            .take()
            .filter(|(old, _)| *old != thread)
            .map(|(old, _)| Command::UnwatchThread(Unwatch { thread: old }));
        Transition {
            command: release,
            change: Some(Change::ThreadSnapshot {
                thread,
                state: Box::new(snapshot.state),
            }),
        }
    }

    const fn cursor(&mut self) -> Cursor {
        Cursor {
            stream: StreamId(self.ticket.next().number()),
            seq: None,
        }
    }

    pub(crate) fn accepts_directory(&self, delta: &Delta<Vec<WorkspaceChange>>) -> bool {
        self.workspace.is_some_and(|cursor| {
            cursor.stream == delta.stream
                && cursor.seq == Some(delta.base)
                && delta.seq > delta.base
        })
    }

    pub(crate) fn lagged(&self, gap: &viz_rpc::NotificationGap) -> Vec<Deferred> {
        let mut events = Vec::new();
        if let Some(cursor) = self.workspace
            && gap.affects(cursor.stream)
        {
            events.push(Deferred::Workspace(cursor.stream));
        }
        if let Some((thread, cursor)) = self.thread
            && gap.affects(cursor.stream)
        {
            events.push(Deferred::Thread {
                thread,
                stream: cursor.stream,
            });
        }
        if let Some((thread, cursor)) = self.git
            && gap.affects(cursor.stream)
        {
            events.push(Deferred::Checkout {
                thread,
                stream: cursor.stream,
            });
        }
        if gap.harnesses {
            events.push(Deferred::Harnesses);
        }
        events
    }

    fn notification(&mut self, notification: Notification) -> Transition {
        match notification {
            Notification::WorkspaceDelta(delta) => {
                let invalidate = delta.change.contains(&WorkspaceChange::Resync);
                match self
                    .workspace
                    .as_mut()
                    .map(|cursor| cursor.delta(&delta, invalidate))
                {
                    Some(Acceptance::Resync) => {
                        return self.apply(Event::WatchWorkspace);
                    }
                    Some(Acceptance::Apply) => {
                        self.recovery.directory_delta(delta.seq, &delta.change);
                        // The server emits an empty workspace delta to advance
                        // an idle watch. It changes no UI state, but it must
                        // still move the replay cursor.
                        if delta.change.is_empty() {
                            return Transition::default();
                        }
                        return Change::Workspace {
                            seq: delta.seq,
                            changes: delta.change,
                        }
                        .into();
                    }
                    _ => {}
                }
            }
            Notification::ThreadDelta(delta) => {
                let active = self.thread.as_mut().and_then(|(thread, cursor)| {
                    let thread = *thread;
                    let outcome = match &delta.change {
                        ThreadChange::Live(_)
                            if cursor.stream == delta.stream && cursor.seq == Some(delta.seq) =>
                        {
                            Acceptance::Apply
                        }
                        ThreadChange::Live(_) => Acceptance::Ignore,
                        _ => cursor.delta(&delta, delta.change == ThreadChange::Reset),
                    };
                    match outcome {
                        Acceptance::Ignore => None,
                        outcome => Some((thread, outcome)),
                    }
                });
                let matched = active.or_else(|| {
                    self.previous_thread.as_mut().and_then(|(thread, cursor)| {
                        let thread = *thread;
                        match cursor.delta(&delta, false) {
                            Acceptance::Ignore => None,
                            outcome => Some((thread, outcome)),
                        }
                    })
                });
                if let Some((thread, outcome)) = matched {
                    match outcome {
                        Acceptance::Resync => return self.apply(Event::RecoverThread(thread)),
                        Acceptance::Apply => {
                            self.recovery.thread_delta(thread, delta.seq, &delta.change);
                            // A cursor watermark only advances the replay
                            // position. Emitting it as a UI change would run a
                            // full reconciliation for an idle watch.
                            if delta.change == ThreadChange::Cursor {
                                return Transition::default();
                            }
                            return Change::Thread {
                                thread,
                                change: delta.change,
                            }
                            .into();
                        }
                        Acceptance::Ignore => {}
                    }
                }
            }
            Notification::GitDelta(delta) => {
                if let Some((thread, cursor)) = self.git.as_mut() {
                    let thread = *thread;
                    match cursor.delta(&delta, false) {
                        Acceptance::Resync => return self.apply(Event::WatchGit(thread)),
                        Acceptance::Apply => {
                            return Change::Git {
                                thread,
                                status: delta.change,
                            }
                            .into();
                        }
                        Acceptance::Ignore => {}
                    }
                }
            }
            Notification::HarnessesChanged(_) => return Change::Harnesses.into(),
        }
        Transition::default()
    }
}

#[cfg(test)]
mod tests {
    use viz_protocol::{AttachmentCapabilities, JournalEpoch, ThreadState, ThreadStatus};

    use super::*;
    use crate::workspace::WorkspaceReplica;

    const THREAD: ThreadId = ThreadId::from_u128(1);
    const OTHER: ThreadId = ThreadId::from_u128(2);

    fn thread_state() -> ThreadState {
        ThreadState {
            status: ThreadStatus::Idle,
            harness: String::new(),
            project: None,
            worktree: None,
            cwd: String::new(),
            options: Vec::new(),
            commands: Vec::new(),
            attachments: AttachmentCapabilities { images: false },
            live: None,
            usage: None,
            requests: Vec::new(),
            requests_next: None,
            queue: Vec::new(),
            queue_next: None,
            held: false,
            setup_failure: None,
            capacity: None,
        }
    }

    fn deferred_git(stream: StreamId) -> Deferred {
        Deferred::Checkout {
            thread: THREAD,
            stream,
        }
    }

    #[test]
    fn a_thread_cursor_advances_recovery_without_a_change() {
        let epoch = JournalEpoch::from_u128(1);
        let mut core = Core {
            thread: Some((
                THREAD,
                Cursor {
                    stream: StreamId(7),
                    seq: Some(3),
                },
            )),
            ..Core::default()
        };
        core.recovery
            .install_thread(THREAD, JournalCursor { epoch, seq: 3 }, &thread_state());

        let transition = core.apply(Event::Notification(Notification::ThreadDelta(Delta {
            stream: StreamId(7),
            base: 3,
            seq: 9,
            change: ThreadChange::Cursor,
        })));

        assert!(transition.change.is_none());
        let (_, cursor, _) = core
            .recovery
            .thread
            .as_ref()
            .expect("installed thread recovery");
        assert_eq!(*cursor, JournalCursor { epoch, seq: 9 });
    }

    #[test]
    fn an_empty_workspace_delta_advances_recovery_without_a_change() {
        let epoch = JournalEpoch::from_u128(1);
        let mut core = Core {
            workspace: Some(Cursor {
                stream: StreamId(8),
                seq: Some(2),
            }),
            ..Core::default()
        };
        core.recovery
            .install_directory(JournalCursor { epoch, seq: 2 }, WorkspaceReplica::default());

        let transition = core.apply(Event::Notification(Notification::WorkspaceDelta(Delta {
            stream: StreamId(8),
            base: 2,
            seq: 9,
            change: Vec::new(),
        })));

        assert!(transition.change.is_none());
        let (cursor, _) = core
            .recovery
            .workspace
            .as_ref()
            .expect("installed workspace recovery");
        assert_eq!(*cursor, JournalCursor { epoch, seq: 9 });
    }

    #[test]
    fn a_checkout_recovery_is_stale_after_its_thread_is_removed() {
        let mut core = Core {
            git: Some((
                THREAD,
                Cursor {
                    stream: StreamId(7),
                    seq: Some(1),
                },
            )),
            ..Core::default()
        };
        let deferred = deferred_git(StreamId(7));
        assert!(deferred.is_current(&core));

        core.apply(Event::ThreadRemoved(THREAD));

        assert!(!deferred.is_current(&core));
    }

    #[test]
    fn a_thread_recovery_is_stale_after_a_replacement_watch() {
        let mut core = Core {
            thread: Some((
                THREAD,
                Cursor {
                    stream: StreamId(7),
                    seq: Some(1),
                },
            )),
            ..Core::default()
        };
        let deferred = Deferred::Thread {
            thread: THREAD,
            stream: StreamId(7),
        };
        core.apply(Event::WatchThread(OTHER));

        assert!(!deferred.is_current(&core));
    }
}
