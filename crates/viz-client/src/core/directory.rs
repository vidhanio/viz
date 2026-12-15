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
