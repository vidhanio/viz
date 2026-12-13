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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use viz_protocol::{Lifecycle, Project, ProjectId, WorkspaceSnapshot};

    use super::*;
    use crate::workspace::WorkspaceReplica;

    /// One generated thread: its parent among the threads before it, and its
    /// project, archive and settled state.
    type Shape = (Option<prop::sample::Index>, u8, bool, bool);

    fn id(index: usize) -> ThreadId {
        ThreadId::from_u128(u128::try_from(index).unwrap_or(u128::MAX) + 1)
    }

    fn workspace(shapes: &[Shape]) -> WorkspaceReplica {
        let projects = [None, Some("/a"), Some("/gone")];
        let threads = shapes
            .iter()
            .enumerate()
            .map(
                |(index, (parent, project, archived, settled))| ThreadSummary {
                    id: id(index),
                    title: format!("t{index}"),
                    harness: "h".into(),
                    harness_name: "H".into(),
                    model: None,
                    thinking: None,
                    project: projects[usize::from(*project) % projects.len()].map(str::to_owned),
                    worktree: None,
                    parent: parent
                        .filter(|_| index > 0)
                        .map(|parent| id(parent.index(index))),
                    parent_environment: None,
                    status: ThreadStatus::Idle,
                    awaiting_question: false,
                    waiting_on: 0,
                    lifecycle: Lifecycle {
                        standing: if *settled {
                            Standing::Settled { at: 1 }
                        } else {
                            Standing::Open
                        },
                        archived: *archived,
                        unread: false,
                    },
                    last_input_at: None,
                    updated_at: i64::try_from(index).unwrap_or(i64::MAX),
                },
            )
            .collect();
        WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                draft_summaries: Vec::new(),
                projects: vec![Project {
                    id: ProjectId::new(),
                    name: "a".into(),
                    path: "/a".into(),
                    head: viz_protocol::CheckoutHead::Directory,
                }],
                threads,
                delegated: Vec::new(),
            },
        )
    }

    /// A thread is reachable in a list when it is listed or nested under a
    /// listed thread.
    fn reachable(
        workspace: &Core,
        listed: &[(&Owner, &ThreadSummary)],
        thread: &ThreadSummary,
    ) -> bool {
        let mut current = Some(thread);
        while let Some(thread) = current {
            if listed.iter().any(|(_, listed)| listed.id == thread.id) {
                return true;
            }
            current = workspace
                .nesting_parent(workspace.owner(), thread)
                .map(|(_, parent)| parent);
        }
        false
    }

    proptest! {
        /// Every thread a list's policy accepts is listed or reachable under a
        /// listed parent, every resume tab lists each thread at most once, and
        /// a thread sits in exactly one of Active, Done and Archived.
        #[test]
        fn no_thread_drops_out_of_its_list(
            shapes in prop::collection::vec(
                (prop::option::of(any::<prop::sample::Index>()), any::<u8>(), any::<bool>(), any::<bool>()),
                0..12,
            ),
            filter in prop_oneof![
                Just(ProjectFilter::All),
                Just(ProjectFilter::NoProject(Owner::Gateway)),
                Just(ProjectFilter::Project(Owner::Gateway,"/a".into())),
            ],
        ) {
            let mut core = Core::default(); *core.workspace_mut() = workspace(&shapes);
            let triage = ThreadQuery::Triage { filter: &filter, open: None };
            let queries = [
                triage,
                ThreadQuery::Resume { view: ResumeView::Project, here: Some("/a") },
                ThreadQuery::Resume { view: ResumeView::Active, here: Some("/a") },
                ThreadQuery::Resume { view: ResumeView::Done, here: None },
                ThreadQuery::Resume { view: ResumeView::Archived, here: None },
            ];
            for query in queries {
                let listed = core.list_threads(query);
                let mut ids: Vec<_> = listed.iter().map(|(_,thread)| thread.id).collect();
                ids.sort_unstable();
                ids.dedup();
                prop_assert_eq!(ids.len(), listed.len(), "a thread listed twice");
                for thread in core.workspace().threads().filter(|thread| query.accepts(core.owner(),thread, &core)) {
                    prop_assert!(reachable(&core, &listed, thread), "{} dropped out of {:?}", thread.title, query);
                }
            }
            for thread in core.workspace().threads() {
                let tabs = [ResumeView::Active, ResumeView::Done, ResumeView::Archived]
                    .into_iter()
                    .filter(|view| ThreadQuery::Resume { view: *view, here: None }.accepts(core.owner(),thread, &core))
                    .count();
                prop_assert_eq!(tabs, 1);
            }
        }
    }
}
