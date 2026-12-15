//! Triage presentation derived from directory facts.
use std::cmp::Reverse;

use viz_protocol::{Standing, ThreadId, ThreadStatus, ThreadSummary};

use crate::{core::Core, workspace::Owner};

/// The part of the thread list a thread belongs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Shelf {
    /// Running, queued, or waiting for work it delegated.
    Working,
    Active,
    Settled,
    Archived,
}

/// Why a thread wants the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attention {
    /// The agent awaits an answer.
    Question,
    /// Its last run failed, unseen.
    Failure,
    /// Something finished, unseen.
    Unread,
}

/// Presentation of an opened or unopened thread.
pub trait ThreadTriage {
    fn shelf(&self) -> Shelf;
    fn attention(&self) -> Option<Attention>;
    fn triage_order(&self) -> (Shelf, bool, Reverse<i64>, Reverse<ThreadId>);
}

impl ThreadTriage for ThreadSummary {
    fn shelf(&self) -> Shelf {
        if self.lifecycle.archived {
            Shelf::Archived
        } else if matches!(self.lifecycle.standing, Standing::Settled { .. }) {
            Shelf::Settled
        } else if self.awaiting_question
            || self.status == ThreadStatus::Working
            || self.waiting_on > 0
        {
            Shelf::Working
        } else {
            Shelf::Active
        }
    }

    fn attention(&self) -> Option<Attention> {
        if self.awaiting_question {
            Some(Attention::Question)
        } else if !self.lifecycle.unread {
            None
        } else if self.status == ThreadStatus::Failed {
            Some(Attention::Failure)
        } else {
            Some(Attention::Unread)
        }
    }

    fn triage_order(&self) -> (Shelf, bool, Reverse<i64>, Reverse<ThreadId>) {
        let group = self.shelf();
        let time = match (group, self.lifecycle.standing) {
            (Shelf::Settled, Standing::Settled { at }) => at,
            _ => self.updated_at,
        };
        (
            group,
            group == Shelf::Working && !self.awaiting_question,
            Reverse(time),
            Reverse(self.id),
        )
    }
}

/// Which threads a project filter keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProjectFilter {
    /// Threads from every project, and projectless threads.
    #[default]
    All,
    /// Only threads in this project path.
    Project(Owner, String),
    /// Only projectless threads. A thread whose project is no longer
    /// registered counts as projectless.
    NoProject(Owner),
}

impl ProjectFilter {
    /// Whether a thread in `project` passes this filter in `workspace`.
    #[must_use]
    pub fn accepts(&self, project: Option<&str>, owner: &Owner, core: &Core) -> bool {
        let registered = project.filter(|path| core.replica(owner).project(path).is_some());
        match self {
            Self::All => true,
            Self::Project(origin, path) => origin == owner && registered == Some(path.as_str()),
            Self::NoProject(origin) => origin == owner && registered.is_none(),
        }
    }
}

/// A tab of the resume list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeView {
    /// Unarchived threads in the project the client started in.
    Project,
    /// Threads working or still open.
    Active,
    /// Settled threads.
    Done,
    Archived,
}

/// Which threads a list shows, and in what order.
///
/// Either way a child stands under its parent when the parent is in the same
/// list, and on its own otherwise, so no thread drops out of a list its shelf
/// belongs in.
#[derive(Debug, Clone, Copy)]
pub enum ThreadQuery<'a> {
    /// The triage shelves, unarchived and in triage order. The `open` thread
    /// always stands on its own.
    Triage {
        filter: &'a ProjectFilter,
        open: Option<ThreadId>,
    },
    /// One resume tab: threads in the project `here` first, then projects by
    /// their latest thread, each newest first.
    Resume {
        view: ResumeView,
        here: Option<&'a str>,
    },
}

impl ThreadQuery<'_> {
    pub(crate) fn accepts(self, owner: &Owner, thread: &ThreadSummary, core: &Core) -> bool {
        let project = thread.project.as_deref();
        let place = thread.shelf();
        match self {
            Self::Triage { filter, .. } => {
                place != Shelf::Archived && filter.accepts(project, owner, core)
            }
            Self::Resume { view, here } => match view {
                ResumeView::Project => {
                    place != Shelf::Archived
                        && owner == core.owner()
                        && here.is_some()
                        && project == here
                }
                ResumeView::Active => matches!(place, Shelf::Working | Shelf::Active),
                ResumeView::Done => place == Shelf::Settled,
                ResumeView::Archived => place == Shelf::Archived,
            },
        }
    }

    pub(crate) fn stands_alone(self, thread: &ThreadSummary) -> bool {
        matches!(self, Self::Triage { open: Some(open), .. } if open == thread.id)
    }
}
