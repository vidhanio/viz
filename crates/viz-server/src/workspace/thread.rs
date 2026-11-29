//! Thread lifetime and thread-scoped transactions. Harness and Git effects
//! run on either side of the commit as required by their ownership.

use std::{path::Path, sync::Arc, time::Duration};

use toasty::{Executor, Model};
use viz_protocol::{
    LaunchThread, Launched, Patch, RunId, SendInput, SendMode, Sent, ThreadId, ThreadUpdated,
    UpdateThread, Withdrawal,
};

use super::{
    Workspace,
    admission::selection,
    attachments,
    drafts::thread_draft_id,
    notifications::EntityChange,
    reconcile::StoredWorktreeRelease,
    runs::{self, NewRun},
    sql,
    store::{self, NewThread, SavedSession, StoredThread},
    worker::Intent,
    worktree::{self, Placement},
};
use crate::{
    acp::Housekeeping,
    error::Error,
    tasks,
    wire::NewEntry,
    workspace::decisions::{placement, requests, runs as decisions, threads, titles},
};

#[derive(Debug, Model)]
#[table = "launch_requests"]
pub(super) struct StoredLaunch {
    #[key]
    request_id: String,
    thread: Vec<u8>,
    run: Option<Vec<u8>>,
}

impl StoredLaunch {
    async fn read(
        db: &mut dyn Executor,
        request_id: Option<&str>,
    ) -> Result<Option<Launched>, Error> {
        let Some(request_id) = request_id else {
            return Ok(None);
        };
        Self::filter_by_request_id(request_id)
            .first()
            .exec(db)
            .await?
            .map(|row| {
                Ok(Launched {
                    thread: ThreadId::from_uuid(
                        uuid::Uuid::from_slice(&row.thread).map_err(Error::corrupt)?,
                    ),
                    run: row
                        .run
                        .as_deref()
                        .map(uuid::Uuid::from_slice)
                        .transpose()
                        .map_err(Error::corrupt)?
                        .map(RunId::from_uuid),
                })
            })
            .transpose()
    }
}

/// The hidden instruction a resumed run sends the agent.
const RESUME_PROMPT: &str = "Continue from where you left off.";

impl Workspace {
    /// Launches a thread; a worktree target is resolved, and a new worktree
    /// created, before the thread is recorded, and removed again if the
    /// launch fails or repeats an earlier request. That work runs as a tracked
    /// job, so a caller that stops waiting cannot strand a new worktree.
    pub(super) async fn launch(
        self: &Arc<Self>,
        principal_key: String,
        mut args: LaunchThread,
    ) -> Result<Launched, Error> {
        if let Some(project) = args.placement.project.clone() {
            let preferences = self
                .db
                .orm_read(move |db| {
                    Box::pin(async move {
                        {
                            Ok(store::StoredProject::require(db, &project)
                                .await?
                                .settings
                                .0)
                        }
                    })
                })
                .await?;
            crate::workspace::decisions::projects::launch_defaults(&mut args, preferences);
        }
        let Some(target) = args.placement.worktree.clone() else {
            return self
                .launch_in(principal_key, args, None)
                .await
                .map(|(launched, _)| launched);
        };
        let project = args
            .placement
            .project
            .clone()
            .ok_or(placement::Rejection::NoProject)?;
        let request_id = args.request_id.clone();
        let project_for_read = project.clone();
        if let Some(found) = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    {
                        if let Some(found) = StoredLaunch::read(
                            tx,
                            request_id
                                .as_ref()
                                .map(viz_protocol::IdempotencyKey::as_str),
                        )
                        .await?
                        {
                            return Ok(Some(found));
                        }
                        store::StoredProject::require(tx, &project_for_read).await?;
                        Ok(None)
                    }
                })
            })
            .await?
        {
            return Ok(found);
        }
        let title = args.title.clone().unwrap_or_else(|| {
            titles::from_prompt(args.prompt.as_ref().map_or("", |prompt| &prompt.text))
        });
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move {
                let placement = workspace
                    .place(&project, Path::new(&project), &target, &title)
                    .await?;
                let result = workspace
                    .launch_in(principal_key, args, Some(&placement))
                    .await;
                if !matches!(result, Ok((_, true))) {
                    worktree::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result.map(|(launched, _)| launched)
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Records a launched thread, or returns the thread an earlier request
    /// with the same ID launched (with `false`).
    async fn launch_in(
        self: &Arc<Self>,
        principal_key: String,
        args: LaunchThread,
        placement: Option<&Placement>,
    ) -> Result<(Launched, bool), Error> {
        let scratch = if args.placement.project.is_none() && placement.is_none() {
            let title = args.title.as_deref().map_or_else(
                || titles::from_prompt(args.prompt.as_ref().map_or("", |prompt| &prompt.text)),
                str::to_owned,
            );
            Some(self.prepare_scratch(&title).await?)
        } else {
            None
        };
        let result = self
            .launch_tx(principal_key, args, placement, scratch.as_ref())
            .await;
        if !matches!(result, Ok((_, true)))
            && let Some(scratch) = scratch
        {
            scratch.discard().await;
        }
        result
    }

    async fn launch_tx(
        self: &Arc<Self>,
        principal_key: String,
        args: LaunchThread,
        placement: Option<&Placement>,
        scratch: Option<&super::scratch::PreparedScratch>,
    ) -> Result<(Launched, bool), Error> {
        let placement_checkout = placement.map(|p| p.checkout.clone());
        let scratch_cwd = scratch.map(|s| s.cwd.clone());
        let ws = Arc::clone(self);
        let (launched, created) = self
            .db
            .orm_write(async move |mut db| {
                let (launched, created) = sql::orm_transaction(&mut db, async |tx| {
                    if let Some(found) = StoredLaunch::read(
                        tx,
                        args.request_id
                            .as_ref()
                            .map(viz_protocol::IdempotencyKey::as_str),
                    )
                    .await?
                    {
                        return Ok((found, false));
                    }
                    threads::validate_title(args.title.as_deref())?;
                    let (harness, config) = ws.harness(args.placement.harness.as_deref())?;
                    let access = if let Some(mode) = args.access {
                        let options = super::sessions::StoredCatalog::load(tx, harness)
                            .await?
                            .map_or_else(Vec::new, |catalog| {
                                catalog.options(config, args.placement.model.as_deref())
                            });
                        Some(requests::choose(&options, &mode)?)
                    } else {
                        None
                    };
                    let checkout = match (placement_checkout, scratch_cwd) {
                        (Some(checkout), _) => checkout,
                        (None, Some(cwd)) => placement::Checkout {
                            cwd,
                            worktree: None,
                        },
                        (None, None) => {
                            let cwd = if let Some(project) = args.placement.project.as_deref() {
                                store::StoredProject::require(tx, project).await?;
                                project.to_owned()
                            } else {
                                store::path_text(ws.default_cwd())?.to_owned()
                            };
                            placement::Checkout {
                                cwd,
                                worktree: None,
                            }
                        }
                    };
                    let session = SavedSession {
                        desired: args.options,
                        selection: selection(args.placement.model, args.placement.thinking),
                        ..SavedSession::default()
                    };
                    let thread = store::create_thread_record(
                        &ws.reservations,
                        tx,
                        &NewThread {
                            harness,
                            checkout: &checkout,
                            project: args.placement.project.as_deref(),
                            parent: None,
                            parent_environment: None,
                            title: args.title.as_deref(),
                            session,
                        },
                    )
                    .await?;
                    if access.is_some() {
                        store::save_thread_access(tx, thread, access).await?;
                    }
                    let run = if let Some(prompt) = &args.prompt {
                        attachments::claim_prompt(tx, &ws.leases, &principal_key, thread, prompt)
                            .await?;
                        Some(runs::enqueue(tx, thread, NewRun::new(prompt)).await?)
                    } else {
                        None
                    };
                    if let Some(request_id) = args.request_id {
                        StoredLaunch::create()
                            .request_id(request_id.as_str())
                            .thread(thread.as_uuid().as_bytes().to_vec())
                            .run(run.map(|id| id.as_uuid().as_bytes().to_vec()))
                            .exec(tx)
                            .await?;
                    }
                    Ok((Launched { thread, run }, true))
                })
                .await?;
                if created {
                    ws.kick(launched.thread, launched.run.is_none());
                }
                Ok((launched, created))
            })
            .await?;
        if created {
            self.relist(launched.thread);
        }
        Ok((launched, created))
    }

    pub(crate) async fn send(
        self: &Arc<Self>,
        principal_key: String,
        args: SendInput,
    ) -> Result<Sent, Error> {
        let thread = args.thread;
        let ws = Arc::clone(self);
        let (sent, created) = self
            .db
            .orm_write(async move |mut db| {
                let (sent, created, steer) = sql::orm_transaction(&mut db, async |tx| {
                    StoredThread::require(tx, thread).await?;
                    let previous = match &args.request_id {
                        Some(request_id) => {
                            runs::by_request(tx, thread, request_id.as_str()).await?
                        }
                        None => None,
                    };
                    let state = decisions::SubmissionState {
                        previous,
                        active: if args.mode == Some(SendMode::Steer) && previous.is_none() {
                            runs::active_run_from(tx, thread).await?
                        } else {
                            None
                        },
                    };
                    let (place, steer) = match decisions::submit(state, args.mode) {
                        decisions::Submission::Replay(run) => {
                            return Ok((Sent { run }, false, None));
                        }
                        decisions::Submission::Enqueue { place, steer } => (place, steer),
                    };
                    attachments::claim_prompt(tx, &ws.leases, &principal_key, thread, &args.prompt)
                        .await?;
                    let run = runs::enqueue(
                        tx,
                        thread,
                        NewRun {
                            request_id: args
                                .request_id
                                .as_ref()
                                .map(viz_protocol::IdempotencyKey::as_str),
                            place,
                            steered_from: steer,
                            ..NewRun::new(&args.prompt)
                        },
                    )
                    .await?;
                    if let Some(active) = steer {
                        store::withdraw_pending(tx, Some(active), Withdrawal::Steered).await?;
                    }
                    Ok((Sent { run }, true, steer))
                })
                .await?;
                if created {
                    if let Some(active) = steer {
                        ws.steer_active(thread, active);
                    }
                    ws.kick(thread, false);
                }
                Ok((sent, created))
            })
            .await?;
        if created {
            self.relist(thread);
        }
        Ok(sent)
    }

    /// Queue a run that asks the agent to continue, marked by a `resumed`
    /// entry in place of a prompt.
    pub(crate) async fn resume_thread(self: &Arc<Self>, thread: ThreadId) -> Result<Sent, Error> {
        let ws = Arc::clone(self);
        let sent = self
            .db
            .orm_write_tx(move |tx| {
                Box::pin(async move {
                    StoredThread::require(tx, thread).await?;
                    let data = NewEntry::Resumed;
                    let entry = store::append_entry(
                        tx,
                        thread,
                        &data,
                        &store::PreparedEntry::inline(&data)?,
                    )
                    .await?;
                    let prompt = viz_protocol::Prompt::new(RESUME_PROMPT);
                    let run = runs::enqueue(
                        tx,
                        thread,
                        NewRun {
                            existing_entry: Some(entry),
                            ..NewRun::new(&prompt)
                        },
                    )
                    .await?;
                    Ok(Sent { run })
                })
            })
            .await?;
        ws.kick(thread, false);
        self.relist(thread);
        Ok(sent)
    }

    /// Call after committing the withdrawal of the run's pending requests.
    pub(super) fn steer_active(&self, thread: ThreadId, active: RunId) {
        self.requests.release_run(active);
        if let Some(driver) = self.workers.get(thread) {
            driver.signal(active, Intent::Steer);
        }
    }

    pub(crate) async fn stop(
        &self,
        thread: ThreadId,
        requested: Option<RunId>,
    ) -> Result<(), Error> {
        let requests = Arc::clone(&self.requests);
        let workers = Arc::clone(&self.workers);
        let (active, suppressed) = self
            .db
            .orm_write(async move |mut db| {
                let (active, suppressed) = sql::orm_transaction(&mut db, async |tx| {
                    StoredThread::require(tx, thread).await?;
                    if let Some(run) = requested
                        && runs::read_run(tx, thread, Some(run)).await?.is_none()
                    {
                        return Err(Error::NoRun { thread, run });
                    }
                    let cancellation = runs::cancel(tx, thread, requested).await?;
                    let families = tasks::store::stop_thread_families(
                        tx,
                        thread,
                        requested,
                        cancellation.active,
                        &cancellation.queued,
                    )
                    .await?;
                    let family_active =
                        runs::cancel_subset(tx, thread, &families.family_runs).await?;
                    let active = cancellation.active.or(family_active);
                    if let Some(active) = active {
                        store::withdraw_pending(tx, Some(active), Withdrawal::Cancelled).await?;
                    }
                    Ok((active, families.suppressed))
                })
                .await?;
                if let Some(active) = active {
                    requests.release_run(active);
                    if let Some(driver) = workers.get(thread) {
                        driver.signal(active, Intent::Stop);
                    }
                }
                Ok((active, suppressed))
            })
            .await?;
        for (task, parent) in suppressed {
            self.task_upserted(task, Some(parent));
        }
        self.settled(thread);
        if let Some(active) = active {
            let result = self
                .wait_run(thread, Some(active), Duration::from_secs(120))
                .await?;
            if result.timed_out {
                return Err(Error::unavailable("ACP cancellation is still in progress"));
            }
        }
        Ok(())
    }

    /// Cancels all queued runs in `runs` in one transaction before signalling
    /// `Intent::Stop` on any running member so the worker cannot claim a queued
    /// steer or wake run as the active run settles.
    pub(crate) async fn stop_family_runs(
        &self,
        thread: ThreadId,
        runs: &[RunId],
    ) -> Result<(), Error> {
        if runs.is_empty() {
            return Ok(());
        }
        let targets = runs.to_vec();
        let requests = Arc::clone(&self.requests);
        let workers = Arc::clone(&self.workers);
        let existed = self
            .db
            .orm_write(async move |mut db| {
                let outcome = sql::orm_transaction(&mut db, async |tx| {
                    if StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
                        .count()
                        .exec(tx)
                        .await?
                        == 0
                    {
                        return Ok(None);
                    }
                    let active = runs::cancel_subset(tx, thread, &targets).await?;
                    if let Some(active) = active {
                        store::withdraw_pending(tx, Some(active), Withdrawal::Cancelled).await?;
                    }
                    Ok(Some(active))
                })
                .await?;
                if let Some(Some(active)) = outcome {
                    requests.release_run(active);
                    if let Some(driver) = workers.get(thread) {
                        driver.signal(active, Intent::Stop);
                    }
                }
                Ok(outcome.is_some())
            })
            .await?;
        if existed {
            self.settled(thread);
        }
        Ok(())
    }

    pub(super) async fn update(&self, args: UpdateThread) -> Result<ThreadUpdated, Error> {
        let UpdateThread {
            thread,
            title,
            project,
        } = args;
        let changes = threads::Changes { title, project };
        let (current, updated) = self
            .db
            .orm_write_tx(move |tx| {
                Box::pin(async move {
                    let (current, in_worktree) = store::metadata(tx, thread).await?;
                    if let Patch::Set(project) = &changes.project {
                        store::StoredProject::require(tx, project).await?;
                    }
                    let updated = threads::update(current.clone(), in_worktree, changes)?;
                    store::save_metadata(tx, thread, &updated).await?;
                    Ok((current, updated))
                })
            })
            .await?;
        if let threads::Title::User(title) = &updated.title
            && updated.title != current.title
            && let Some(driver) = self.workers.get(thread)
        {
            driver.title(title.clone());
        }
        self.relist(thread);
        Ok(store::updated(&current, &updated))
    }

    /// Deletes a thread, and with `remove_worktree` the clean worktree viz
    /// created for it once its harness has stopped. Runs as a tracked job so
    /// a committed deletion always goes on to remove the worktree.
    pub(super) async fn delete(
        self: &Arc<Self>,
        thread: ThreadId,
        remove_worktree: bool,
    ) -> Result<(), Error> {
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move { workspace.delete_now(thread, remove_worktree).await })
            .await
            .map_err(viz_git::Error::from)?
    }

    async fn delete_now(
        self: &Arc<Self>,
        thread: ThreadId,
        remove_worktree: bool,
    ) -> Result<(), Error> {
        let reserved = if remove_worktree {
            let path = self
                .db
                .orm_read(move |db| {
                    Box::pin(async move {
                        {
                            let binding =
                                StoredThread::require(db, thread).await?.into_binding()?;
                            binding
                                .checkout
                                .worktree
                                .ok_or_else(|| Error::invalid("the thread runs in no worktree"))
                        }
                    })
                })
                .await?;
            if !worktree::managed(&self.worktrees, &path).await {
                return Err(placement::Rejection::Unmanaged(path).into());
            }
            let path_for_write = path.clone();
            let ws = Arc::clone(self);
            let (reservation, idle_driver) = self
                .db
                .orm_write(async move |mut db| {
                    let binding = StoredThread::require(&mut db, thread)
                        .await?
                        .into_binding()?;
                    if binding.checkout.worktree.as_deref() != Some(path_for_write.as_str()) {
                        return Err(threads::Rejection::Moved.into());
                    }
                    runs::require_idle(&mut db, thread).await?;
                    Self::require_unused(&mut db, &path_for_write, Some(thread)).await?;
                    let reservation = ws.reserve(Path::new(&path_for_write))?;
                    let driver = ws.workers.remove(thread);
                    Ok((reservation, driver))
                })
                .await?;
            if let Some(driver) = idle_driver {
                driver.close().await;
            }
            let token = worktree::prepare_release(&path).await?;
            Some((path, token, reservation))
        } else {
            None
        };
        let release = reserved
            .as_ref()
            .map(|(path, token, _)| (path.clone(), token.clone()));
        let workers = Arc::clone(&self.workers);
        let updates = Arc::clone(&self.updates);
        let (driver, binding, tasks, draft) = self
            .db
            .orm_write(async move |mut db| {
                let (binding, tasks, draft) = sql::orm_transaction(&mut db, async |tx| {
                    let record = StoredThread::require(tx, thread).await?;
                    let binding = record.into_binding()?;
                    if let Some((path, token)) = release {
                        if binding.checkout.worktree.as_deref() != Some(path.as_str()) {
                            return Err(threads::Rejection::Moved.into());
                        }
                        runs::require_idle(tx, thread).await?;
                        Self::require_unused(tx, &path, Some(thread)).await?;
                        StoredWorktreeRelease::upsert_by_path(path)
                            .token(token)
                            .exec(tx)
                            .await?;
                    }
                    let tasks = tasks::store::release(tx, thread).await?;
                    let draft = thread_draft_id(tx, thread).await?;
                    StoredThread::delete_by_id(tx, thread.as_uuid().as_bytes().to_vec()).await?;
                    Ok((binding, tasks, draft))
                })
                .await?;
                updates.remove(thread);
                let driver = workers.remove(thread);
                Ok((driver, binding, tasks, draft))
            })
            .await?;
        self.publish_deletion(thread, tasks, draft);
        self.due.notify_one();
        if let Some(driver) = driver {
            driver.close().await;
        }
        self.housekeep(&binding, Housekeeping::Delete);
        match tokio::fs::remove_dir_all(self.attachment_dir(thread)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%thread, %error, "removing materialized thread attachments");
            }
        }
        if let Some((path, _, _reservation)) = reserved {
            self.remove_released_worktree(&path).await?;
            if let Some(project) = binding.project {
                self.project_changed(project);
            }
        }
        Ok(())
    }

    fn publish_deletion(
        &self,
        thread: ThreadId,
        tasks: tasks::store::ReleasedTasks,
        draft: Option<viz_protocol::DraftId>,
    ) {
        self.thread_removed(thread);
        for task in tasks.stopped {
            self.task_upserted(task, None);
        }
        for task in tasks.removed {
            self.task_removed(task, None);
        }
        if let Some(draft) = draft {
            self.emit_entity(EntityChange::DraftRemoved(draft));
        }
    }
}
