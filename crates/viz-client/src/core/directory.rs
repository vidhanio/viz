//! Thread commands and replaceable workspace searches.
use viz_protocol::{
    DeleteThread, FileSearchMatch, Lifecycle, Patch, SearchFiles, SearchHit, SearchThreads,
    Standing, ThreadDeleted, ThreadId, TriageAction, TriageThread, UpdateThread,
};

use super::{Core, Effect};
use crate::{Client, Error, Ticket, workspace::Edit};

/// Work requested by a directory or composer view.
#[derive(Debug, Clone)]
pub enum Request {
    /// Change the title or project.
    Update(UpdateThread),
    /// Apply a lifecycle action at the supplied optimistic settlement time.
    Triage(TriageThread, i64),
    /// Delete with the user's checkout choice.
    Delete(DeleteThread),
    /// Search committed transcripts.
    Search(SearchThreads),
    /// Complete paths in the displayed root.
    Files(SearchFiles),
}

impl Request {
    /// Name a thread without changing its project.
    #[must_use]
    pub const fn rename(thread: ThreadId, title: String) -> Self {
        Self::Update(UpdateThread {
            thread,
            title: Patch::Set(title),
            project: Patch::Keep,
        })
    }

    /// Capture the UI clock before entering Core.
    #[must_use]
    pub fn triage(thread: ThreadId, action: TriageAction) -> Self {
        Self::Triage(TriageThread { thread, action }, crate::time::now_ms())
    }
}

/// A directory request issued by Core.
pub type Job = crate::job::Job<Request>;
/// A completed request awaiting admission.
pub type Reply = crate::job::Reply<Request, crate::Result<Outcome>>;

#[derive(Debug)]
/// Directory changes and search results.
pub enum Outcome {
    /// Revision of an edit.
    Updated(u64),
    /// Revision and prior lifecycle for undo.
    Triaged(u64, Lifecycle),
    /// Deletion result.
    Deleted(ThreadDeleted),
    /// Transcript matches.
    Hits(Vec<SearchHit>),
    /// Path matches.
    Files(Vec<FileSearchMatch>),
}

/// Run a request or present its admitted outcome.
#[derive(Debug)]
pub enum DirectoryEffect {
    /// Execute outside Core.
    Run(Job),
    /// Previous lifecycle for undo.
    Triaged(TriageThread, Lifecycle),
    /// The deletion committed but Git kept the checkout.
    Kept { path: String, error: String },
    /// Latest transcript matches.
    Hits(String, Vec<SearchHit>),
    /// Latest file matches.
    Files(String, Vec<FileSearchMatch>),
    /// Rejected request, after rollback.
    Failed(Request, Error),
}

impl Job {
    pub(super) fn issue(core: &mut Core, request: Request) -> Vec<Effect> {
        let Some(session) = core.current_session() else {
            return vec![Effect::DirectoryJob(DirectoryEffect::Failed(
                request,
                Error::Closed("Offline".into()),
            ))];
        };
        let ticket = core.tickets.next();
        match &request {
            Request::Search(_) => core.searches.threads = Some(ticket),
            Request::Files(_) => core.searches.files = Some(ticket),
            Request::Delete(_) => {}
            Request::Update(params) => {
                if let Patch::Set(title) = &params.title {
                    core.workspace_mut().hold_thread_edit(
                        ticket,
                        params.thread,
                        Edit::Title(title.clone()),
                    );
                }
                if params.project != Patch::Keep {
                    core.workspace_mut().hold_thread_edit(
                        ticket,
                        params.thread,
                        Edit::Project(params.project.clone().apply(None)),
                    );
                }
            }
            Request::Triage(params, at) => {
                let mut hold = |field| {
                    core.workspace_mut()
                        .hold_thread_edit(ticket, params.thread, field);
                };
                match &params.action {
                    TriageAction::Settle => {
                        hold(Edit::Standing(Standing::Settled { at: *at }));
                        hold(Edit::Unread(false));
                    }
                    TriageAction::Reopen => hold(Edit::Standing(Standing::Open)),
                    TriageAction::Archive => hold(Edit::Archived(true)),
                    TriageAction::Unarchive => hold(Edit::Archived(false)),
                    TriageAction::MarkUnread => hold(Edit::Unread(true)),
                    TriageAction::MarkRead => hold(Edit::Unread(false)),
                    TriageAction::Restore { lifecycle } => {
                        hold(Edit::Standing(lifecycle.standing));
                        hold(Edit::Archived(lifecycle.archived));
                        hold(Edit::Unread(lifecycle.unread));
                    }
                }
            }
        }
        let job = Self::new(session, ticket, request);
        vec![Effect::DirectoryJob(DirectoryEffect::Run(job))]
    }

    /// Execute the issued RPC.
    pub async fn run(self, client: Client) -> Reply {
        let result = self.fetch(client).await;
        crate::job::Reply(self, result)
    }

    async fn fetch(&self, client: Client) -> crate::Result<Outcome> {
        Ok(match &self.request {
            Request::Update(params) => {
                Outcome::Updated(client.request_revisioned(params).await?.rev)
            }
            Request::Triage(params, _) => {
                let reply = client.request_revisioned(params).await?;
                Outcome::Triaged(reply.rev, reply.value.prior)
            }
            Request::Delete(params) => Outcome::Deleted(client.request(params).await?),
            Request::Search(params) => Outcome::Hits(client.request(params).await?.hits),
            Request::Files(params) => Outcome::Files(client.request(params).await?.files),
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct Searches {
    pub(super) threads: Option<Ticket>,
    pub(super) files: Option<Ticket>,
}

impl Reply {
    pub(super) fn apply(self, core: &mut Core, project: Option<String>) -> Vec<Effect> {
        let mut effects = Vec::new();
        let ticket = self.0.ticket;
        let expected = match &self.0.request {
            Request::Search(_) => core.searches.threads,
            Request::Files(_) => core.searches.files,
            Request::Update(_) | Request::Triage(..) | Request::Delete(_) => Some(ticket),
        };
        let Some((request, result)) = self.admit(core.current_session(), expected) else {
            return effects;
        };
        match &request {
            Request::Search(_) => core.cancel_search(),
            Request::Files(params) => {
                core.cancel_files();
                if core.file_root(project).as_ref() != Some(&params.root) {
                    return effects;
                }
            }
            Request::Update(_) | Request::Triage(..) | Request::Delete(_) => {}
        }
        let display = match (request, result) {
            (request, Err(error)) => {
                core.workspace_mut().finish_thread_edit(ticket);
                DirectoryEffect::Failed(request, error)
            }
            (_, Ok(Outcome::Updated(rev))) => {
                core.workspace_mut().acknowledge_thread_edit(ticket, rev);
                return effects;
            }
            (Request::Triage(params, _), Ok(Outcome::Triaged(rev, prior))) => {
                core.workspace_mut().acknowledge_thread_edit(ticket, rev);
                if params.action == TriageAction::Archive {
                    effects = core.fallback(params.thread);
                }
                DirectoryEffect::Triaged(params, prior)
            }
            (Request::Delete(params), Ok(Outcome::Deleted(deleted))) => {
                effects = core.fallback(params.thread);
                let ThreadDeleted::RemovalFailed { path, error } = deleted else {
                    return effects;
                };
                DirectoryEffect::Kept { path, error }
            }
            (Request::Search(params), Ok(Outcome::Hits(hits))) => {
                DirectoryEffect::Hits(params.query, hits)
            }
            (Request::Files(params), Ok(Outcome::Files(files))) => {
                DirectoryEffect::Files(params.query, files)
            }
            _ => return effects,
        };
        effects.push(Effect::DirectoryJob(display));
        effects
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use viz_protocol::WorkspaceChange;

    use super::*;
    use crate::{
        SessionId,
        core::{Msg, tests::restore},
        workspace::tests::thread,
    };

    fn issue(core: &mut Core, request: Request) -> Job {
        let target = core.target();
        let effects = core.update(Msg::Directory(request));
        assert_eq!(core.target(), target);
        let [Effect::DirectoryJob(DirectoryEffect::Run(job))] = effects.as_slice() else {
            panic!("expected job: {effects:?}")
        };
        job.clone()
    }

    fn answer(core: &mut Core, job: Job, result: crate::Result<Outcome>) -> Vec<Effect> {
        core.update(Msg::DirectoryReply(
            Box::new(crate::job::Reply(job, result)),
            Some("project".into()),
        ))
    }

    proptest! {
        #[test]
        fn directory_edits_and_searches_survive_reordering(
            order in any::<[u8; 7]>(),
            rename in any::<bool>(),
            archive in any::<bool>(),
            deletion in prop_oneof![
                Just(None),
                Just(Some(ThreadDeleted::Removed { path: "/tree".into() })),
                Just(Some(ThreadDeleted::RemovalFailed {
                    path: "/tree".into(),
                    error: "dirty".into(),
                })),
            ],
            steps in prop::collection::vec((0..7u8, any::<usize>()), 1..60)
        ) {
            let mut core = Core::default();
            drop(core.update(Msg::Session(Box::new(restore(SessionId(1), None)))));
            Scenario { rename, archive, deletion }.mutations(&mut core, order);
            queries(&mut core, steps);
        }
    }

    struct Scenario {
        rename: bool,
        archive: bool,
        deletion: Option<ThreadDeleted>,
    }

    impl Scenario {
        fn mutations(&self, core: &mut Core, order: [u8; 7]) {
            let child = ThreadId::from_u128(2);
            let parent = ThreadId::from_u128(1);
            drop(core.update(Msg::Open(child)));
            let rename = issue(core, Request::rename(child, "mine".into()));
            let triage = issue(core, Request::triage(child, TriageAction::Archive));
            let delete = issue(
                core,
                Request::Delete(DeleteThread {
                    thread: child,
                    remove_worktree: true,
                }),
            );
            let mut events = [0, 1, 2, 3, 4, 5, 6];
            events.sort_by_key(|index| order[*index]);
            let mut revision = 1;
            let mut renamed = true;
            let mut archived = true;
            let mut deleted = false;
            let mut archive_done = false;
            for event in events {
                match event {
                    0 => {
                        renamed = self.rename;
                        let result = renamed
                            .then_some(Outcome::Updated(4))
                            .ok_or_else(|| Error::Closed("rejected".into()));
                        assert_eq!(answer(core, rename.clone(), result).is_empty(), renamed);
                    }
                    1 => {
                        archived = self.archive;
                        archive_done = archived;
                        let result = archived
                            .then(|| Outcome::Triaged(5, Lifecycle::default()))
                            .ok_or_else(|| Error::Closed("working".into()));
                        answer(core, triage.clone(), result);
                    }
                    2 => {
                        self.deleted(core, delete.clone());
                        deleted = self.deletion.is_some();
                    }
                    seq => {
                        let seq = u64::try_from(seq).expect("small revision");
                        revision = revision.max(seq);
                        self.server(core, seq, parent);
                    }
                }
                let selected = if deleted || archive_done {
                    parent
                } else {
                    child
                };
                assert_eq!(core.thread(), Some(selected));
                let row = core
                    .workspace()
                    .summary(child)
                    .expect("directory removal still pending");
                assert_eq!(row.lifecycle.archived, archived);
                Self::check_title(row, revision, renamed);
            }
        }

        fn check_title(row: &viz_protocol::ThreadSummary, revision: u64, renamed: bool) {
            let title = if renamed {
                "mine"
            } else if revision == 1 {
                "child"
            } else {
                "server"
            };
            assert_eq!(row.title, title);
            if revision > 1 {
                assert_eq!(u64::try_from(row.updated_at), Ok(revision));
            }
        }

        fn deleted(&self, core: &mut Core, job: Job) {
            let result = self
                .deletion
                .clone()
                .map(Outcome::Deleted)
                .ok_or_else(|| Error::Closed("busy".into()));
            let effects = answer(core, job, result);
            assert_eq!(
                effects.iter().any(|effect| matches!(
                    effect,
                    Effect::DirectoryJob(DirectoryEffect::Kept { .. })
                )),
                matches!(self.deletion, Some(ThreadDeleted::RemovalFailed { .. }))
            );
        }

        fn server(&self, core: &mut Core, seq: u64, parent: ThreadId) {
            let title = if seq >= 4 && self.rename {
                "mine"
            } else {
                "server"
            };
            let mut row = thread(2, title);
            row.parent = Some(parent);
            row.lifecycle.archived = seq >= 5 && self.archive;
            row.updated_at = i64::try_from(seq).expect("small revision");
            core.directory(
                seq,
                vec![WorkspaceChange::ThreadUpsert {
                    thread: Box::new(row),
                }],
            );
        }
    }

    fn queries(core: &mut Core, steps: Vec<(u8, usize)>) {
        let mut pending = Vec::new();
        let mut latest = [None, None];
        let mut session = 1;
        for (step, key) in steps {
            match step {
                0 | 1 => {
                    let query = (key % 2).to_string();
                    let request = if step == 0 {
                        Request::Search(SearchThreads { query, limit: None })
                    } else {
                        let root = core
                            .file_root(Some("project".into()))
                            .expect("composer root");
                        Request::Files(SearchFiles {
                            root,
                            query,
                            limit: None,
                        })
                    };
                    let job = issue(core, request);
                    latest[usize::from(step)] = Some(job.ticket);
                    pending.push(job);
                }
                2 => {
                    let old = core.target();
                    drop(
                        core.update(Msg::Open(ThreadId::from_u128(if key.is_multiple_of(2) {
                            1
                        } else {
                            2
                        }))),
                    );
                    if old != core.target() {
                        latest = [None, None];
                    }
                }
                3 => {
                    session += 1;
                    drop(core.update(Msg::Session(Box::new(restore(SessionId(session), None)))));
                    latest = [None, None];
                }
                4.. if !pending.is_empty() => {
                    let job = pending.swap_remove(key % pending.len());
                    let (slot, result) = if matches!(job.request, Request::Search(_)) {
                        (0, Outcome::Hits(Vec::new()))
                    } else {
                        (1, Outcome::Files(Vec::new()))
                    };
                    let admitted = latest[slot] == Some(job.ticket);
                    if admitted {
                        latest[slot] = None;
                    }
                    assert_eq!(!answer(core, job, Ok(result)).is_empty(), admitted);
                }
                _ => {}
            }
        }
    }
}
