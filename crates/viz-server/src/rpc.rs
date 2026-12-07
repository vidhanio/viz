//! Typed JSON-RPC dispatch with capability-scoped authorization.
//!
//! Only the transport adapter decodes input and encodes results; every route
//! enforces [`viz_protocol::Method::SCOPE`] against the caller's authenticated
//! [`CallCtx`] before parsing params or invoking a typed operation.

use std::{future::Future, path::Path, pin::Pin, sync::Arc, time::Duration};

use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use viz_protocol::{
    AnswerChild, AnswerRequest, AttachmentContent, Base64Bytes, BranchList, BrowseFolders,
    CancelChild, CancelDelivery, ChildQuestion, ChildThreads, ConfigureThread, CreateProject,
    DelegateThread, DeleteDraft, DeleteThread, DraftSaved, Empty, EntryContent, EnvironmentList,
    FileBytes, FileList, FileRoot, HarnessList, HarnessOptions, HarnessOptionsResult,
    ImportSession, LaunchThread, ListBranches, ListChildren, ListEntries, ListEnvironments,
    ListHarnessSessions, ListHarnesses, ListProjects, ListQueue, ListRequests, ListThreads,
    ListWorktrees, Method, MoveThread, ProjectResult, ReadAttachment, ReadChild, ReadChildQuestion,
    ReadDraft, ReadEntry, ReadFile, ReadFileBytes, ReadGitDiff, ReadRequestBody, ReadThreadState,
    ReleaseQueue, RemoveProject, RemoveQueuedInput, RemoveWorktree, RetrySetup, SaveDraft,
    SearchFiles, SearchHits, SearchThreads, SendInput, StageBlob, StopThread, ThreadStateResult,
    TriageThread, Unwatch, UnwatchGit, UpdateProject, UpdateThread, WaitThread, Watch, WatchGit,
    WatchWorkspace, limits,
};

use crate::{
    error::{Error, RequestError},
    server::{Server, socket},
    wire::encode,
    workspace::{projects, runs, threads, transcript},
};

/// Authenticated transport principal established by the connection handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Principal {
    /// Local user connected over the `0600` Unix domain socket.
    Local,
    /// Peer environment asserted by a caller on the private Unix socket.
    Peer(Arc<str>),
}

impl Principal {
    /// Stable principal key scoping staged content-plane blobs.
    pub(crate) fn key(&self) -> String {
        match self {
            Self::Local => "local".to_owned(),
            Self::Peer(id) => format!("peer:{id}"),
        }
    }
}

/// Authenticated caller context threaded through every RPC dispatch and
/// content-plane session.
#[derive(Debug, Clone)]
pub(crate) struct CallCtx {
    pub(crate) principal: Principal,
    pub(crate) scope: viz_protocol::MethodScope,
}

impl CallCtx {
    /// Context for an operator session: a client of this environment,
    /// including a user whose client is proxied here through a peer.
    pub(crate) const fn operator(principal: Principal) -> Self {
        Self {
            principal,
            scope: viz_protocol::MethodScope::OPERATOR,
        }
    }

    /// Context for a peer acting as itself: delegating, or reading threads
    /// for its agents.
    pub(crate) const fn peer(principal: Principal) -> Self {
        Self {
            principal,
            scope: viz_protocol::MethodScope::PEER,
        }
    }

    pub(crate) fn authorize<M: Method>(&self) -> Result<(), Error> {
        self.require(M::SCOPE, M::NAME)
    }

    pub(crate) fn params<M: Method>(&self, raw: &str) -> Result<M, Error> {
        self.authorize::<M>()?;
        parse(raw)
    }

    /// The environment this connection delegates for: `Some` only on a peer
    /// link (`x-viz-peer-rpc`), which acts for one of its threads.
    ///
    /// A user proxied through a peer also arrives as [`Principal::Peer`], but
    /// with operator scope: they act as themselves, so their launches are
    /// local children and their answers are the user's. The scope, not the
    /// principal, is the authority.
    pub(crate) fn delegator(&self) -> Option<&str> {
        match &self.principal {
            Principal::Peer(source)
                if !self.scope.intersects(viz_protocol::MethodScope::OPERATOR) =>
            {
                Some(source)
            }
            Principal::Peer(_) | Principal::Local => None,
        }
    }

    /// Verifies that this caller holds at least one capability bit in
    /// `required`.
    pub(crate) fn require(
        &self,
        required: viz_protocol::MethodScope,
        label: &str,
    ) -> Result<(), Error> {
        if self.scope.intersects(required) {
            Ok(())
        } else {
            Err(RequestError::Forbidden(label.to_owned()).into())
        }
    }
}

pub(crate) fn parse<T: DeserializeOwned>(raw: &str) -> Result<T, Error> {
    serde_json::from_str(raw).map_err(Error::Params)
}

pub(crate) fn unknown(method: &str) -> Error {
    RequestError::UnknownMethod(method.to_owned()).into()
}

type RpcResult<'a> = Pin<Box<dyn Future<Output = Result<Box<RawValue>, Error>> + Send + 'a>>;
pub(crate) type ServiceCall<C> = for<'a> fn(&'a C, &'a CallCtx, &'a str) -> RpcResult<'a>;
type SessionCall<C> = for<'a> fn(&'a mut C, &'a CallCtx, &'a str) -> RpcResult<'a>;

#[derive(Clone, Copy)]
pub(crate) enum Route {
    Service(ServiceCall<Server>),
    Subscription(SessionCall<socket::Subscriptions>),
    Checkout(SessionCall<socket::CheckoutWatches>),
}

/// The one method-name dispatch table. Each arm parses its own typed params,
/// enforces the method's declared scope, and encodes the typed response.
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive dispatch match is the design; splitting it would reintroduce routing layers"
)]
pub(crate) fn route(method: &str) -> Option<Route> {
    match method {
        ListEnvironments::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let _: ListEnvironments = ctx.params::<ListEnvironments>(raw)?;
                encode(EnvironmentList {
                    environments: server.peers.list(),
                })
            })
        })),
        ReadAttachment::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadAttachment>(raw)?;
                let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, input.max_bytes);
                let (bytes, total, mime) = server
                    .workspace
                    .read_attachment(input.thread, &input.attachment, input.variant, limit)
                    .await?;
                whole("attachment", total, limit)?;
                encode(AttachmentContent {
                    mime,
                    data: Base64Bytes(bytes),
                })
            })
        })),
        ReadFileBytes::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadFileBytes>(raw)?;
                let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, input.max_bytes);
                let (bytes, total, mime) = server
                    .workspace
                    .read_file(input.root, &input.path, input.variant, limit)
                    .await?;
                whole("file", total, limit)?;
                encode(FileBytes {
                    mime,
                    data: Base64Bytes(bytes),
                })
            })
        })),
        ReadEntry::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadEntry>(raw)?;
                let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, input.max_bytes);
                let (bytes, total, revision) = server
                    .workspace
                    .read_entry(input.thread, input.entry, limit)
                    .await?;
                whole("entry", total, limit)?;
                encode(EntryContent {
                    revision,
                    data: Base64Bytes(bytes),
                })
            })
        })),
        ReadRequestBody::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadRequestBody>(raw)?;
                encode(
                    server
                        .read_request_body(input.thread, input.request, input.max_bytes)
                        .await?,
                )
            })
        })),
        StageBlob::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<StageBlob>(raw)?;
                whole(
                    "blob",
                    input.data.0.len() as u64,
                    limits::ATTACHMENT_TOTAL_BYTES,
                )?;
                encode(
                    server
                        .workspace
                        .stage_blob(&ctx.principal.key(), input.name, input.mime, input.data.0)
                        .await?,
                )
            })
        })),
        CancelChild::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<CancelChild>(raw)?;
                encode(
                    server
                        .delegations
                        .cancel(input.thread, input.parent)
                        .await?,
                )
            })
        })),
        DelegateThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<DelegateThread>(raw)?;
                encode(server.delegations.delegate(input).await?)
            })
        })),
        ListChildren::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListChildren>(raw)?;
                encode(ChildThreads {
                    children: server.delegations.list(input.parent).await?,
                })
            })
        })),
        ReadChild::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadChild>(raw)?;
                encode(server.delegations.read(input.thread, input.run).await?)
            })
        })),
        ReadChildQuestion::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadChildQuestion>(raw)?;
                encode(ChildQuestion {
                    question: server.delegations.question(input.thread, input.run).await?,
                })
            })
        })),
        AnswerChild::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<AnswerChild>(raw)?;
                encode(server.delegations.answer(input).await?)
            })
        })),
        ListThreads::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListThreads>(raw)?;
                encode(
                    server
                        .workspace
                        .list_threads(input.archived, input.project.as_deref())
                        .await?,
                )
            })
        })),
        ListEntries::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListEntries>(raw)?;
                encode(
                    server
                        .workspace
                        .entries(
                            input.thread,
                            input.anchor,
                            page_limit(input.limit, usize::from(limits::MAX_PAGE_LIMIT))?,
                        )
                        .await?,
                )
            })
        })),
        ReadThreadState::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadThreadState>(raw)?;
                encode(ThreadStateResult {
                    state: server.workspace.state(input.thread).await?,
                })
            })
        })),
        ListRequests::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListRequests>(raw)?;
                encode(
                    server
                        .workspace
                        .requests(input.thread, input.after, page_limit(input.limit, 50)?)
                        .await?,
                )
            })
        })),
        ListQueue::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListQueue>(raw)?;
                encode(
                    server
                        .workspace
                        .queue(input.thread, input.after, page_limit(input.limit, 50)?)
                        .await?,
                )
            })
        })),
        SearchThreads::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<SearchThreads>(raw)?;
                let limit = page_limit(input.limit, 50)?;
                let hits = server
                    .workspace
                    .db
                    .read(async move |db| transcript::search(db, &input.query, limit).await)
                    .await?;
                encode(SearchHits { hits })
            })
        })),
        SearchFiles::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<SearchFiles>(raw)?;
                let cwd = match input.root {
                    FileRoot::Thread { thread } => {
                        server
                            .workspace
                            .db
                            .read(async move |db| threads::thread_cwd(db, thread).await)
                            .await?
                    }
                    FileRoot::Project { project } => {
                        server
                            .workspace
                            .db
                            .read(async move |db| {
                                Ok(projects::StoredProject::require(db, &project).await?.path)
                            })
                            .await?
                    }
                };
                let files = viz_git::find_files(
                    Path::new(&cwd),
                    &input.query,
                    page_limit(input.limit, 50)?,
                    &server.workspace.closing,
                )
                .await?
                .into_iter()
                .map(|found| viz_protocol::FileSearchMatch {
                    path: found.path.to_string_lossy().into_owned(),
                    kind: match found.kind {
                        viz_git::PathKind::File => viz_protocol::FileSearchKind::File,
                        viz_git::PathKind::Directory => viz_protocol::FileSearchKind::Directory,
                    },
                    score: found.score,
                    positions: found.positions,
                })
                .collect();
                encode(FileList { files })
            })
        })),
        ReadFile::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadFile>(raw)?;
                encode(server.workspace.read_file_preview(input).await?)
            })
        })),
        ReadDraft::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadDraft>(raw)?;
                encode(server.workspace.read_draft(input.draft).await?)
            })
        })),
        SaveDraft::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<SaveDraft>(raw)?;
                encode(DraftSaved {
                    revision: server.workspace.save_draft(input.draft).await?,
                })
            })
        })),
        DeleteDraft::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<DeleteDraft>(raw)?;
                server.workspace.delete_draft(input.draft).await?;
                encode(Empty {})
            })
        })),
        ListProjects::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let _: ListProjects = ctx.params::<ListProjects>(raw)?;
                encode(server.workspace.list_projects().await?)
            })
        })),
        CreateProject::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<CreateProject>(raw)?;
                encode(ProjectResult {
                    project: server
                        .workspace
                        .create_project(&input.path, input.name)
                        .await?,
                })
            })
        })),
        UpdateProject::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<UpdateProject>(raw)?;
                server
                    .workspace
                    .update_project(
                        &input.project,
                        input.name,
                        input.changes.unwrap_or_default(),
                    )
                    .await?;
                encode(ProjectResult {
                    project: server.workspace.read_project(&input.project).await?,
                })
            })
        })),
        BrowseFolders::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<BrowseFolders>(raw)?;
                encode(server.workspace.browse_folders(input).await?)
            })
        })),
        RemoveProject::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<RemoveProject>(raw)?;
                server.workspace.remove_project(&input.project).await?;
                encode(Empty {})
            })
        })),
        ListBranches::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListBranches>(raw)?;
                let project = server
                    .workspace
                    .db
                    .read(async move |db| {
                        Ok(projects::StoredProject::require(db, &input.project)
                            .await?
                            .path)
                    })
                    .await?;
                let query = input.query.unwrap_or_default().to_lowercase();
                let offset = input.offset.unwrap_or_default();
                let limit = page_limit(input.limit, 100)?;
                let repo =
                    viz_git::Repository::discover(Path::new(&project), &server.workspace.closing)
                        .await?;
                let all = repo.branches(&server.workspace.closing).await?;
                let mut branches = all
                    .entries
                    .into_iter()
                    .filter(|branch| branch.name.to_lowercase().contains(&query))
                    .skip(offset)
                    .take(limit + 1)
                    .map(|branch| viz_protocol::GitBranch {
                        name: branch.name,
                        remote: branch.remote,
                        upstream: branch.upstream,
                        checked_out_elsewhere: branch.checked_out_elsewhere,
                    })
                    .collect::<Vec<_>>();
                let next = (branches.len() > limit).then(|| offset.saturating_add(limit));
                branches.truncate(limit);
                encode(BranchList {
                    branches,
                    next,
                    default: all.default,
                })
            })
        })),
        ReadGitDiff::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReadGitDiff>(raw)?;
                encode(server.workspace.git_diff(input.thread).await?)
            })
        })),
        ListWorktrees::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListWorktrees>(raw)?;
                encode(server.workspace.list_worktrees(&input.project).await?)
            })
        })),
        RemoveWorktree::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<RemoveWorktree>(raw)?;
                server
                    .workspace
                    .remove_worktree(&input.path, input.force)
                    .await?;
                encode(Empty {})
            })
        })),
        MoveThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<MoveThread>(raw)?;
                encode(server.workspace.move_thread(input).await?)
            })
        })),
        LaunchThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<LaunchThread>(raw)?;
                encode(server.workspace.launch(ctx.clone(), input).await?)
            })
        })),
        SendInput::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<SendInput>(raw)?;
                encode(server.workspace.send(ctx, input).await?)
            })
        })),
        RemoveQueuedInput::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<RemoveQueuedInput>(raw)?;
                let workspace = Arc::clone(&server.workspace);
                let db = Arc::clone(&workspace.db);
                let removed = db
                    .write(async move |tx| {
                        threads::require_thread(tx, input.thread).await?;
                        let waiting = runs::waiting_group(tx, input.thread).await?;
                        let removed = runs::remove(tx, input.thread, input.run).await?;
                        if let Some(group) = waiting {
                            workspace.wake_quota(tx, &group).await?;
                        }
                        tx.after(move || {
                            workspace.relist(input.thread);
                            workspace.wake(input.thread);
                        });
                        Ok(removed)
                    })
                    .await?;
                encode(removed)
            })
        })),
        WaitThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<WaitThread>(raw)?;
                let timeout = input.timeout_ms.unwrap_or(30_000);
                if timeout > 120_000 {
                    return Err(Error::invalid("timeoutMs must not exceed 120000"));
                }
                encode(
                    server
                        .workspace
                        .wait_run(input.thread, input.run, Duration::from_millis(timeout))
                        .await?,
                )
            })
        })),
        CancelDelivery::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<CancelDelivery>(raw)?;
                encode(server.workspace.cancel_delivery(ctx.clone(), input).await?)
            })
        })),
        StopThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<StopThread>(raw)?;
                encode(server.workspace.stop(ctx, input).await?)
            })
        })),
        RetrySetup::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<RetrySetup>(raw)?;
                server.workspace.retry_setup(input.thread).await?;
                encode(Empty {})
            })
        })),
        ReleaseQueue::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ReleaseQueue>(raw)?;
                server.workspace.release_queue(input.thread).await?;
                encode(Empty {})
            })
        })),
        UpdateThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<UpdateThread>(raw)?;
                encode(server.workspace.update(input).await?)
            })
        })),
        TriageThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<TriageThread>(raw)?;
                encode(server.workspace.triage(input).await?)
            })
        })),
        ConfigureThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ConfigureThread>(raw)?;
                server
                    .workspace
                    .configure(input.thread, input.changes)
                    .await?;
                encode(Empty {})
            })
        })),
        DeleteThread::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<DeleteThread>(raw)?;
                server
                    .workspace
                    .delete(input.thread, input.remove_worktree)
                    .await?;
                encode(Empty {})
            })
        })),
        AnswerRequest::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<AnswerRequest>(raw)?;
                // A delegating peer answers for the thread it delegated from;
                // anyone else, including a user proxied through a peer, as the
                // user.
                let (by, from) = match (ctx.delegator(), input.on_behalf_of) {
                    (Some(peer), Some(parent)) => (
                        viz_protocol::AnsweredBy::Agent(parent),
                        Some(peer.to_owned()),
                    ),
                    (Some(_), None) => {
                        return Err(Error::invalid("a peer answers on behalf of its thread"));
                    }
                    (None, _) => (viz_protocol::AnsweredBy::User, None),
                };
                encode(server.workspace.answer(input, by, from).await?)
            })
        })),
        ListHarnesses::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let _: ListHarnesses = ctx.params::<ListHarnesses>(raw)?;
                encode(HarnessList {
                    harnesses: server.workspace.list_harnesses().await?,
                })
            })
        })),
        ListHarnessSessions::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ListHarnessSessions>(raw)?;
                encode(server.workspace.harness_sessions(input).await?)
            })
        })),
        ImportSession::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<ImportSession>(raw)?;
                encode(server.workspace.import(input).await?)
            })
        })),
        HarnessOptions::NAME => Some(Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<HarnessOptions>(raw)?;
                let harness = server
                    .workspace
                    .probe_model(&input.harness, &input.model)
                    .await?;
                encode(HarnessOptionsResult { harness })
            })
        })),
        Watch::NAME => Some(Route::Subscription(|state, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<Watch>(raw)?;
                encode(state.watch(ctx, input).await?)
            })
        })),
        Unwatch::NAME => Some(Route::Subscription(|state, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<Unwatch>(raw)?;
                encode(state.unwatch(ctx, input))
            })
        })),
        WatchWorkspace::NAME => Some(Route::Subscription(|state, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<WatchWorkspace>(raw)?;
                encode(state.watch_workspace(ctx, input).await?)
            })
        })),
        WatchGit::NAME => Some(Route::Checkout(|state, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<WatchGit>(raw)?;
                encode(state.watch_git(ctx, input).await?)
            })
        })),
        UnwatchGit::NAME => Some(Route::Checkout(|state, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<UnwatchGit>(raw)?;
                encode(state.unwatch_git(ctx, input))
            })
        })),
        _ => None,
    }
}

pub(crate) fn bounded(hard: usize, requested: u64) -> usize {
    usize::try_from(requested).unwrap_or(usize::MAX).min(hard)
}

pub(crate) fn whole(what: &str, total: u64, limit: usize) -> Result<(), Error> {
    if total > limit as u64 {
        return Err(Error::invalid(format!(
            "{what} too large to transfer ({} MiB > {} MiB)",
            total.div_ceil(limits::MIB as u64),
            (limit as u64).div_ceil(limits::MIB as u64)
        )));
    }
    Ok(())
}

fn page_limit(limit: Option<u16>, default: usize) -> Result<usize, Error> {
    match limit {
        None => Ok(default),
        Some(limit @ 1..=limits::MAX_PAGE_LIMIT) => Ok(limit.into()),
        Some(_) => Err(Error::invalid(format!(
            "limit must be between 1 and {}",
            limits::MAX_PAGE_LIMIT
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_peer_link_delegates() {
        let peer = || Principal::Peer(Arc::from("laptop"));
        assert_eq!(CallCtx::peer(peer()).delegator(), Some("laptop"));
        assert_eq!(CallCtx::operator(peer()).delegator(), None);
        assert_eq!(CallCtx::operator(Principal::Local).delegator(), None);
    }
}
