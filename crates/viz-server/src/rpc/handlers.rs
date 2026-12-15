//! The server's handler for each service-lane operation. Each impl receives
//! params already authorized and parsed by [`super::route`] and returns the
//! method's declared wire response.

use std::{future::ready, path::Path, time::Duration};

use viz_protocol::{
    AnswerChild, AnswerRequest, AnsweredRequest, BlobContent, BlobInfo, Bot, BotCommit, BotHistory,
    BotHome, BranchList, BrowseFolders, CancelChild, CancelDelivery, CancelReminder, CancelWork,
    ChildQuestion, ChildThread, ChildThreads, ChildWaited, ConfigureThread, CreateProject,
    DeleteDraft, DeleteThread, DeliveryCancelled, DraftBody, DraftWritten, Dream, DreamList, Empty,
    EntryContent, EntryPage, EnvironmentList, FileBytes, FileContent, FileList, FileRoot,
    FolderEntries, ForkThread, GitDiff, GitStatus, HarnessOptions, HarnessOptionsResult,
    HistoryHits, LaunchThread, Launched, ListBranches, ListChildren, ListDreams, ListEntries,
    ListEnvironments, ListProjects, ListReminders, ListRequests, ListThreads, ListWorktrees,
    MoveThread, Moved, OpenBotHome, ProjectList, ProjectResult, PutBlob, React, ReadBlob,
    ReadBotHistory, ReadChild, ReadChildQuestion, ReadDraft, ReadEntry, ReadFile, ReadFileBytes,
    ReadGitDiff, ReadGitStatus, ReadRequestBody, ReadThreadState, Reminder, ReminderList,
    RemoveProject, RemoveWorktree, RenameProject, Reply, RequestBody, RequestPage, RetrySetup,
    RevertBot, Revisioned, SaveDraft, SearchFiles, SearchHistory, SearchHits, SearchThreads,
    SendChild, SendInput, Sent, SetReminder, ShowBot, SpawnChild, StartDream, StopThread, Stopped,
    ThreadDeleted, ThreadList, ThreadStateResult, ThreadUpdated, ThreadsWaited, TriageThread,
    Triaged, UpdateThread, WaitChild, WaitResult, WaitThread, WaitThreads, WireBytes, WorktreeList,
    limits,
};

use super::{CallCtx, Handle, bounded, page_limit, whole};
use crate::{
    error::Error,
    server::Server,
    workspace::{projects, threads, transcript},
};

impl Handle<ListEnvironments> for Server {
    fn handle(
        &self,
        _: &CallCtx,
        _: ListEnvironments,
    ) -> impl Future<Output = Result<EnvironmentList, Error>> {
        ready(Ok(EnvironmentList {
            environments: self.peers.list(),
        }))
    }
}

impl Handle<ReadBlob> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadBlob) -> Result<BlobContent, Error> {
        let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, input.max_bytes);
        let (bytes, total, mime) = self.workspace.read_blob_content(&input.blob, limit).await?;
        whole("blob", total, limit)?;
        Ok(BlobContent {
            mime,
            data: WireBytes(bytes),
        })
    }
}

impl Handle<ReadFileBytes> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadFileBytes) -> Result<FileBytes, Error> {
        let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, input.max_bytes);
        let (bytes, total, mime) = self
            .workspace
            .read_file(input.root, &input.path, limit)
            .await?;
        whole("file", total, limit)?;
        Ok(FileBytes {
            mime,
            data: WireBytes(bytes),
        })
    }
}

impl Handle<ReadEntry> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadEntry) -> Result<EntryContent, Error> {
        let limit = bounded(limits::ATTACHMENT_TOTAL_BYTES, input.max_bytes);
        let (content, total) = self.workspace.read_entry(input.thread, input.entry).await?;
        whole("entry", total, limit)?;
        Ok(content)
    }
}

impl Handle<ReadRequestBody> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadRequestBody) -> Result<RequestBody, Error> {
        self.workspace.request_body(input).await
    }
}

impl Handle<PutBlob> for Server {
    async fn handle(&self, _: &CallCtx, input: PutBlob) -> Result<BlobInfo, Error> {
        whole(
            "blob",
            input.data.0.len() as u64,
            limits::ATTACHMENT_TOTAL_BYTES,
        )?;
        self.workspace
            .put_blob(input.name, input.mime, input.data.0)
            .await
    }
}

impl Handle<CancelChild> for Server {
    async fn handle(&self, ctx: &CallCtx, input: CancelChild) -> Result<ChildThread, Error> {
        self.delegations
            .cancel(input.thread, ctx.caller_thread(), ctx.agent_authority())
            .await
    }
}

impl Handle<SpawnChild> for Server {
    async fn handle(&self, ctx: &CallCtx, input: SpawnChild) -> Result<ChildThread, Error> {
        self.delegations
            .spawn(ctx.require_thread()?, input, ctx.agent_authority())
            .await
    }
}

impl Handle<SendChild> for Server {
    async fn handle(&self, ctx: &CallCtx, input: SendChild) -> Result<ChildThread, Error> {
        self.delegations
            .send(ctx.require_thread()?, input, ctx.agent_authority())
            .await
    }
}

impl Handle<ListChildren> for Server {
    async fn handle(&self, ctx: &CallCtx, _: ListChildren) -> Result<ChildThreads, Error> {
        Ok(ChildThreads {
            children: self.delegations.list(ctx.caller_thread()).await?,
        })
    }
}

impl Handle<ReadChild> for Server {
    async fn handle(&self, ctx: &CallCtx, input: ReadChild) -> Result<ChildThread, Error> {
        self.delegations
            .read(ctx.caller_thread(), input.thread, input.run)
            .await
    }
}

impl Handle<ReadChildQuestion> for Server {
    async fn handle(
        &self,
        ctx: &CallCtx,
        input: ReadChildQuestion,
    ) -> Result<ChildQuestion, Error> {
        Ok(ChildQuestion {
            question: self
                .delegations
                .question(ctx.caller_thread(), input.thread, input.run)
                .await?,
        })
    }
}

impl Handle<AnswerChild> for Server {
    async fn handle(&self, ctx: &CallCtx, input: AnswerChild) -> Result<AnsweredRequest, Error> {
        self.delegations
            .answer(ctx.require_thread()?, input, ctx.agent_authority())
            .await
    }
}

impl Handle<WaitThread> for Server {
    async fn handle(&self, _: &CallCtx, input: WaitThread) -> Result<WaitResult, Error> {
        self.workspace
            .wait_run(
                input.thread,
                input.run,
                input.until,
                wait_timeout(input.timeout_ms)?,
            )
            .await
    }
}

impl Handle<WaitThreads> for Server {
    async fn handle(&self, _: &CallCtx, input: WaitThreads) -> Result<ThreadsWaited, Error> {
        if input.waits.len() > limits::MAX_THREAD_WAITS {
            return Err(Error::invalid(format!(
                "at most {} waits fit in one call",
                limits::MAX_THREAD_WAITS
            )));
        }
        let timeout = wait_timeout(Some(input.timeout_ms))?;
        let ended = self.workspace.wait_runs(input.waits, timeout).await;
        Ok(ThreadsWaited { ended })
    }
}

impl Handle<WaitChild> for Server {
    async fn handle(&self, ctx: &CallCtx, input: WaitChild) -> Result<ChildWaited, Error> {
        let timeout = wait_timeout(input.timeout_ms)?;
        self.delegations
            .wait_child(ctx.caller_thread(), input.thread, input.run, timeout)
            .await
    }
}

/// A wait's timeout: 30 seconds unless given, and at most two minutes.
fn wait_timeout(timeout_ms: Option<u64>) -> Result<Duration, Error> {
    let timeout = timeout_ms.unwrap_or(30_000);
    if timeout > 120_000 {
        return Err(Error::invalid("timeout_ms must not exceed 120000"));
    }
    Ok(Duration::from_millis(timeout))
}

impl Handle<ReadThreadState> for Server {
    async fn handle(
        &self,
        _: &CallCtx,
        input: ReadThreadState,
    ) -> Result<ThreadStateResult, Error> {
        Ok(ThreadStateResult {
            state: self.workspace.state(input.thread).await?,
        })
    }
}

impl Handle<ListRequests> for Server {
    async fn handle(&self, _: &CallCtx, input: ListRequests) -> Result<RequestPage, Error> {
        self.workspace
            .requests(input.thread, input.after, page_limit(input.limit, 50)?)
            .await
    }
}

impl Handle<ListThreads> for Server {
    async fn handle(&self, _: &CallCtx, input: ListThreads) -> Result<ThreadList, Error> {
        self.workspace
            .list_threads(input.archived, input.project.as_deref())
            .await
    }
}

impl Handle<UpdateThread> for Server {
    async fn handle(
        &self,
        _: &CallCtx,
        input: UpdateThread,
    ) -> Result<Revisioned<ThreadUpdated>, Error> {
        self.workspace.update(input).await
    }
}

impl Handle<TriageThread> for Server {
    async fn handle(&self, _: &CallCtx, input: TriageThread) -> Result<Revisioned<Triaged>, Error> {
        self.workspace.triage(input).await
    }
}

impl Handle<ConfigureThread> for Server {
    async fn handle(&self, _: &CallCtx, input: ConfigureThread) -> Result<Empty, Error> {
        self.workspace
            .configure(input.thread, input.harness, input.changes)
            .await?;
        Ok(Empty {})
    }
}

impl Handle<StopThread> for Server {
    async fn handle(&self, _: &CallCtx, input: StopThread) -> Result<Stopped, Error> {
        self.workspace.stop(input).await
    }
}

impl Handle<CancelWork> for Server {
    async fn handle(&self, _: &CallCtx, input: CancelWork) -> Result<Empty, Error> {
        self.workspace.cancel_work(input.thread, input.item).await?;
        Ok(Empty {})
    }
}

impl Handle<CancelDelivery> for Server {
    async fn handle(
        &self,
        ctx: &CallCtx,
        input: CancelDelivery,
    ) -> Result<DeliveryCancelled, Error> {
        self.workspace.cancel_delivery(ctx, input).await
    }
}

impl Handle<RetrySetup> for Server {
    async fn handle(&self, _: &CallCtx, input: RetrySetup) -> Result<Empty, Error> {
        self.workspace.retry_setup(input.thread).await?;
        Ok(Empty {})
    }
}

impl Handle<DeleteThread> for Server {
    async fn handle(&self, _: &CallCtx, input: DeleteThread) -> Result<ThreadDeleted, Error> {
        self.workspace
            .delete(input.thread, input.remove_worktree)
            .await
    }
}

impl Handle<ListProjects> for Server {
    async fn handle(&self, _: &CallCtx, _: ListProjects) -> Result<ProjectList, Error> {
        self.workspace.list_projects().await
    }
}

impl Handle<ReadDraft> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadDraft) -> Result<Option<DraftBody>, Error> {
        self.workspace.read_draft(input.draft).await
    }
}

impl Handle<SaveDraft> for Server {
    async fn handle(
        &self,
        _: &CallCtx,
        input: SaveDraft,
    ) -> Result<Revisioned<DraftWritten>, Error> {
        self.workspace.save_draft(input).await
    }
}

impl Handle<DeleteDraft> for Server {
    async fn handle(
        &self,
        _: &CallCtx,
        input: DeleteDraft,
    ) -> Result<Revisioned<DraftWritten>, Error> {
        self.workspace.delete_draft(input).await
    }
}

impl Handle<CreateProject> for Server {
    async fn handle(&self, _: &CallCtx, input: CreateProject) -> Result<ProjectResult, Error> {
        Ok(ProjectResult {
            project: self
                .workspace
                .create_project(&input.path, input.name)
                .await?,
        })
    }
}

impl Handle<RenameProject> for Server {
    async fn handle(&self, _: &CallCtx, input: RenameProject) -> Result<Revisioned<Empty>, Error> {
        self.workspace
            .rename_project(&input.project, input.name)
            .await
    }
}

impl Handle<BrowseFolders> for Server {
    async fn handle(&self, _: &CallCtx, input: BrowseFolders) -> Result<FolderEntries, Error> {
        self.workspace.browse_folders(input).await
    }
}

impl Handle<ReadGitStatus> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadGitStatus) -> Result<GitStatus, Error> {
        let repo = self.workspace.checkout_repository(input.checkout).await?;
        self.workspace.git_status(&repo).await
    }
}

impl Handle<ReadGitDiff> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadGitDiff) -> Result<GitDiff, Error> {
        self.workspace.git_diff(input.checkout).await
    }
}

impl Handle<RemoveProject> for Server {
    async fn handle(&self, _: &CallCtx, input: RemoveProject) -> Result<Empty, Error> {
        self.workspace.remove_project(&input.project).await?;
        Ok(Empty {})
    }
}

impl Handle<HarnessOptions> for Server {
    async fn handle(
        &self,
        _: &CallCtx,
        input: HarnessOptions,
    ) -> Result<HarnessOptionsResult, Error> {
        let harness = self
            .workspace
            .probe_model(&input.harness, &input.model)
            .await?;
        Ok(HarnessOptionsResult { harness })
    }
}

impl Handle<SearchFiles> for Server {
    async fn handle(&self, _: &CallCtx, input: SearchFiles) -> Result<FileList, Error> {
        let cwd = match input.root {
            FileRoot::Thread { thread } => {
                self.workspace
                    .db
                    .read(async move |db| threads::thread_cwd(db, thread).await)
                    .await?
            }
            FileRoot::Project { project } => {
                self.workspace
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
            &self.workspace.closing,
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
        Ok(FileList { files })
    }
}

impl Handle<ReadFile> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadFile) -> Result<FileContent, Error> {
        self.workspace.read_file_preview(input).await
    }
}

impl Handle<LaunchThread> for Server {
    async fn handle(&self, ctx: &CallCtx, input: LaunchThread) -> Result<Launched, Error> {
        self.workspace.launch(ctx.clone(), input).await
    }
}

impl Handle<ForkThread> for Server {
    async fn handle(&self, _: &CallCtx, input: ForkThread) -> Result<Launched, Error> {
        self.workspace.fork_thread(input).await
    }
}

impl Handle<SendInput> for Server {
    async fn handle(&self, ctx: &CallCtx, input: SendInput) -> Result<Sent, Error> {
        self.workspace.send(ctx, input).await
    }
}

impl Handle<SearchThreads> for Server {
    async fn handle(&self, _: &CallCtx, input: SearchThreads) -> Result<SearchHits, Error> {
        let limit = page_limit(input.limit, 50)?;
        let hits = self
            .workspace
            .db
            .read(async move |db| transcript::search(db, &input.query, limit).await)
            .await?;
        Ok(SearchHits { hits })
    }
}

impl Handle<ListEntries> for Server {
    async fn handle(&self, _: &CallCtx, input: ListEntries) -> Result<EntryPage, Error> {
        self.workspace
            .entries(
                input.thread,
                input.anchor,
                page_limit(input.limit, usize::from(limits::MAX_PAGE_LIMIT))?,
            )
            .await
    }
}

impl Handle<AnswerRequest> for Server {
    async fn handle(&self, ctx: &CallCtx, input: AnswerRequest) -> Result<AnsweredRequest, Error> {
        // A delegating peer answers for the thread it delegated from; anyone
        // else, including a user proxied through a peer, as the user.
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
        self.workspace.answer(input, by, from, None).await
    }
}

impl Handle<ListBranches> for Server {
    async fn handle(&self, _: &CallCtx, input: ListBranches) -> Result<BranchList, Error> {
        let project = self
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
            viz_git::Repository::discover(Path::new(&project), &self.workspace.closing).await?;
        let all = repo.branches(&self.workspace.closing).await?;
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
        Ok(BranchList {
            branches,
            next,
            default: all.default,
        })
    }
}

impl Handle<ListWorktrees> for Server {
    async fn handle(&self, _: &CallCtx, input: ListWorktrees) -> Result<WorktreeList, Error> {
        self.workspace.list_worktrees(&input.project).await
    }
}

impl Handle<RemoveWorktree> for Server {
    async fn handle(&self, _: &CallCtx, input: RemoveWorktree) -> Result<Empty, Error> {
        self.workspace
            .remove_worktree(&input.path, input.force)
            .await?;
        Ok(Empty {})
    }
}

impl Handle<MoveThread> for Server {
    async fn handle(&self, _: &CallCtx, input: MoveThread) -> Result<Moved, Error> {
        self.workspace.move_thread(input).await
    }
}

impl Handle<ShowBot> for Server {
    async fn handle(&self, _: &CallCtx, input: ShowBot) -> Result<Bot, Error> {
        self.workspace.show_bot(input.handle).await
    }
}

impl Handle<ReadBotHistory> for Server {
    async fn handle(&self, _: &CallCtx, input: ReadBotHistory) -> Result<BotHistory, Error> {
        Ok(BotHistory {
            commits: self
                .workspace
                .bots
                .history(input.handle, usize::from(input.limit))
                .await?,
        })
    }
}

impl Handle<RevertBot> for Server {
    async fn handle(&self, _: &CallCtx, input: RevertBot) -> Result<BotCommit, Error> {
        self.workspace
            .revert_bot(input.handle, input.revision)
            .await
    }
}

impl Handle<SetReminder> for Server {
    async fn handle(&self, ctx: &CallCtx, input: SetReminder) -> Result<Reminder, Error> {
        let bot = ctx.require_bot()?.clone();
        let authority = ctx.require_agent_authority()?;
        self.workspace
            .set_reminder(bot, input.at, input.text, authority)
            .await
    }
}

impl Handle<SearchHistory> for Server {
    async fn handle(&self, ctx: &CallCtx, input: SearchHistory) -> Result<HistoryHits, Error> {
        let home = ctx.require_thread()?;
        let limit = match input.limit {
            None => 10,
            Some(limit @ 1..=50) => usize::from(limit),
            Some(_) => return Err(Error::invalid("limit must be between 1 and 50")),
        };
        let query = input.query;
        self.workspace
            .db
            .read(async move |db| transcript::search_history(db, home, &query, limit).await)
            .await
    }
}

impl Handle<React> for Server {
    async fn handle(&self, ctx: &CallCtx, input: React) -> Result<Empty, Error> {
        let bot = ctx.require_bot()?.clone();
        let authority = ctx.require_agent_authority()?;
        self.workspace
            .react(bot, input.message, input.emoji, authority)
            .await?;
        Ok(Empty {})
    }
}

impl Handle<Reply> for Server {
    async fn handle(&self, ctx: &CallCtx, input: Reply) -> Result<Empty, Error> {
        let bot = ctx.require_bot()?.clone();
        let authority = ctx.require_agent_authority()?;
        self.workspace
            .reply(bot, input.message, input.text, authority)
            .await?;
        Ok(Empty {})
    }
}

impl Handle<CancelReminder> for Server {
    async fn handle(&self, ctx: &CallCtx, input: CancelReminder) -> Result<Reminder, Error> {
        self.workspace
            .cancel_reminder(input.reminder, ctx.bot().cloned(), ctx.agent_authority())
            .await
    }
}

impl Handle<ListReminders> for Server {
    async fn handle(&self, _: &CallCtx, input: ListReminders) -> Result<ReminderList, Error> {
        Ok(ReminderList {
            reminders: self.workspace.list_reminders(input.handle).await?,
        })
    }
}

impl Handle<StartDream> for Server {
    async fn handle(&self, _: &CallCtx, input: StartDream) -> Result<Dream, Error> {
        self.workspace.start_dream(input.handle).await
    }
}

impl Handle<ListDreams> for Server {
    async fn handle(&self, _: &CallCtx, input: ListDreams) -> Result<DreamList, Error> {
        Ok(DreamList {
            dreams: self.workspace.list_dreams(input.handle).await?,
        })
    }
}

impl Handle<OpenBotHome> for Server {
    async fn handle(&self, _: &CallCtx, input: OpenBotHome) -> Result<BotHome, Error> {
        Ok(BotHome {
            thread: self.workspace.bot_home(input.handle).await?,
        })
    }
}
