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
mod scope;
mod submission;
mod ticket;

pub use async_slot::AsyncSlot;
pub use codec::{DraftAttachment, DraftData, DraftPill, PillRef, RefId};
pub use draft::{DraftWrite, DraftWrites, stage_prompt_attachments, thread_draft, write_draft};
pub use overlay::{Overlay, PendingEdit};
pub use scope::{SessionId, ThreadWatch, WatchPhase};
pub use submission::{
    AttachmentTarget, Submission, SubmissionKey, SubmissionOutcome, fingerprint, submission_id,
};
pub use ticket::Ticket;
use viz_protocol::{
    Delta, GitSnapshot, GitStatus, Notification, Snapshot, StreamId, ThreadChange, ThreadId,
    ThreadSnapshot, Unwatch, UnwatchGit, Watch, WatchGit, WatchWorkspace, WorkspaceChange,
    WorkspaceSnapshot,
};

use crate::Error;

/// A transport operation emitted by the core.
#[derive(Debug, Clone)]
pub(crate) enum Command {
    WatchWorkspace(WatchWorkspace),
    WatchThread(Watch),
    UnwatchThread(Unwatch),
    WatchGit(WatchGit),
    UnwatchGit(UnwatchGit),
}

/// Input to a client session. Notifications and replies are scoped to the
/// current connection by the driver before delivery.
#[derive(Debug)]
pub(crate) enum Event {
    Disconnected,
    WatchWorkspace,
    WatchThread(ThreadId),
    WatchGit(ThreadId),
    UnwatchThread,
    WatchWorkspaceFailed(StreamId),
    WatchThreadFailed(StreamId),
    WatchGitFailed(StreamId),
    UnwatchGit,
    WorkspaceSnapshot(Snapshot<WorkspaceSnapshot>),
    ThreadSnapshot(Box<Snapshot<ThreadSnapshot>>),
    GitSnapshot(GitSnapshot),
    Notification(Notification),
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

/// Tracks subscription identity and sequence within a live connection.
#[derive(Debug, Default)]
pub(crate) struct Core {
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
                    ..Self::default()
                }
            }
            Event::WatchWorkspace => {
                let cursor = self.cursor();
                self.pending_workspace = Some(cursor);
                return Command::WatchWorkspace(WatchWorkspace {
                    stream: cursor.stream,
                })
                .into();
            }
            Event::WatchThread(thread) => {
                let cursor = self.cursor();
                begin_watch(&mut self.thread, &mut self.previous_thread, thread, cursor);
                return Command::WatchThread(Watch {
                    thread,
                    stream: cursor.stream,
                })
                .into();
            }
            Event::WatchGit(thread) => {
                let cursor = self.cursor();
                begin_watch(&mut self.git, &mut self.previous_git, thread, cursor);
                return Command::WatchGit(WatchGit {
                    thread,
                    stream: cursor.stream,
                })
                .into();
            }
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
            Event::UnwatchThread => {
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
                    match cursor.delta(&delta, false) {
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
                        Acceptance::Resync => return self.apply(Event::WatchThread(thread)),
                        Acceptance::Apply => {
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
