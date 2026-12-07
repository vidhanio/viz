//! Thread lifetime and thread-scoped transactions. Harness and Git effects
//! run on either side of the commit as required by their ownership.

use std::{path::Path, sync::Arc};

use tokio::sync::oneshot;
use viz_protocol::{
    CancelDelivery, CancelledDelivery, LaunchThread, Launched, Patch, Prompt, SendInput, Sent,
    StopScope, StopThread, Stopped, ThreadId, ThreadUpdated, UpdateThread, Withdrawal,
};

use super::{
    Workspace, attachments, delegations, git, projects, receipts, requests,
    runs::{self, NewRun, Origin},
    scratch,
    store::{self, NewThread, SavedSession, StoredThread},
    worker::{ThreadMsg, worker_closed},
    worktree::{self, Placement},
};
use crate::{
    acp::{Housekeeping, Selection},
    error::Error,
    rpc::CallCtx,
    workspace::{
        StoredId,
        decisions::{placement, threads, titles},
    },
};

fn selection(model: Option<String>, thinking: Option<String>) -> Option<Selection> {
    (model.is_some() || thinking.is_some()).then_some(Selection { model, thinking })
}

impl Workspace {
    /// Launches a thread; a worktree target is resolved, and a new worktree
    /// created, before the thread is recorded, and removed again if the
    /// launch fails or repeats an earlier request. That work runs as a tracked
    /// job, so a caller that stops waiting cannot strand a new worktree.
    ///
    /// A child of a thread here that names no project runs where its parent
    /// does, and a new worktree for it branches from its parent's checkout.
    ///
    /// A peer delegating ([`CallCtx::delegator`]) names a parent thread on
    /// its own side; every other caller's parent must be a thread here.
    pub(crate) async fn launch(
        self: &Arc<Self>,
        ctx: CallCtx,
        mut args: LaunchThread,
    ) -> Result<Launched, Error> {
        if args.child.is_some() && (args.parent.is_none() || args.request_id.is_none()) {
            return Err(Error::invalid(
                "a preallocated child requires a parent and request id",
            ));
        }
        let key = args.request_id.take();
        let submission = key
            .map(|key| receipts::LAUNCH.bind(&ctx, key, &args))
            .transpose()?;
        // Replay before resolving mutable placement defaults or preparing a
        // checkout. The accepting transaction checks again for racing launches.
        let submission = if let Some(submission) = submission {
            let child = args.child;
            let (submission, replay) = self
                .db
                .read(async move |db| {
                    let replay = submission.replay_delivery(db, child).await?;
                    Ok((submission, replay))
                })
                .await?;
            if let Some(replay) = replay {
                return Ok(replay);
            }
            Some(submission)
        } else {
            None
        };
        let parent = match args.parent {
            Some(parent) if ctx.delegator().is_none() => {
                let binding = self
                    .db
                    .read(async move |db| {
                        Ok(StoredThread::require(db, parent).await?.into_binding())
                    })
                    .await?;
                let within = self.within(&binding).await;
                Some((binding, within))
            }
            _ => None,
        };
        let placed = parent.as_ref().map(|(binding, within)| placement::Placed {
            project: binding.project.as_deref(),
            checkout: &binding.checkout,
            within: *within,
        });
        if args.placement.worktree.is_none()
            && let Some(placed) = placed
        {
            let named = args.placement.project.clone();
            match placement::child(named.as_deref(), Some(placed)) {
                placement::Place::Parent(checkout) => {
                    args.placement.project = placed.project.map(str::to_owned);
                    let shared = Placement {
                        checkout: checkout.clone(),
                        created: None,
                    };
                    return self
                        .launch_in(ctx, args, submission, None, Some(&shared))
                        .await
                        .map(|(launched, _)| launched);
                }
                placement::Place::Project(project) => {
                    args.placement.project = Some(project.to_owned());
                }
                placement::Place::Default => {}
            }
        }
        let default_model = self.project_defaults(&mut args).await?;
        // Without a project there is no checkout to choose; with one, `place`
        // resolves an inherited (`None`) target from its settings.
        if args.placement.project.is_none() && args.placement.worktree.is_none() {
            return self
                .launch_in(ctx, args, submission, default_model, None)
                .await
                .map(|(launched, _)| launched);
        }
        let target = args.placement.worktree.clone();
        let named = args.placement.project.clone();
        let (project, source) = placement::child_worktree(named.as_deref(), placed)?;
        let (project, source) = (project.to_owned(), source.to_owned());
        args.placement.project = Some(project.clone());
        let title = args.title.clone().unwrap_or_else(|| {
            titles::from_prompt(args.prompt.as_ref().map_or("", |prompt| &prompt.text))
        });
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move {
                let placement = workspace
                    .place(&project, Path::new(&source), target.as_ref(), &title)
                    .await?;
                let result = workspace
                    .launch_in(ctx, args, submission, default_model, Some(&placement))
                    .await;
                if !matches!(result, Ok((_, true))) {
                    worktree::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result.map(|(launched, _)| launched)
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Applies the named project's defaults to `args`; see
    /// [`launch_defaults`](crate::workspace::projects::launch_defaults).
    async fn project_defaults(&self, args: &mut LaunchThread) -> Result<Option<String>, Error> {
        let Some(project) = args.placement.project.clone() else {
            return Ok(None);
        };
        let preferences = self
            .db
            .read(async move |db| {
                Ok(projects::StoredProject::require(db, &project)
                    .await?
                    .settings)
            })
            .await?;
        Ok(crate::workspace::projects::launch_defaults(
            args,
            preferences,
        ))
    }

    /// Records a launched thread, or returns the thread an earlier request
    /// with the same ID launched (with `false`).
    async fn launch_in(
        self: &Arc<Self>,
        ctx: CallCtx,
        args: LaunchThread,
        submission: Option<receipts::Submission<Launched>>,
        default_model: Option<String>,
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
        self.launch_tx(ctx, args, submission, default_model, placement, scratch)
            .await
    }

    async fn launch_tx(
        self: &Arc<Self>,
        ctx: CallCtx,
        args: LaunchThread,
        submission: Option<receipts::Submission<Launched>>,
        default_model: Option<String>,
        placement: Option<&Placement>,
        scratch: Option<scratch::PreparedScratch>,
    ) -> Result<(Launched, bool), Error> {
        let placement_checkout = placement.map(|p| p.checkout.clone());

        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                if let Some(submission) = &submission
                    && let Some(found) = submission.replay_delivery(tx, args.child).await?
                {
                    return Ok((found, false));
                }
                threads::validate_title(args.title.as_deref())?;
                let (harness, _) = ws.harness(args.placement.harness.as_deref())?;
                let checkout = match (placement_checkout, scratch) {
                    (Some(checkout), _) => checkout,
                    (None, Some(scratch)) => placement::Checkout {
                        cwd: scratch.adopt(tx).await?,
                        worktree: None,
                    },
                    (None, None) => {
                        let cwd = if let Some(project) = args.placement.project.as_deref() {
                            projects::StoredProject::require(tx, project).await?;
                            project.to_owned()
                        } else {
                            projects::path_text(ws.default_cwd())?.to_owned()
                        };
                        placement::Checkout {
                            cwd,
                            worktree: None,
                        }
                    }
                };
                // A peer delegating names its thread; a parent here must exist.
                let parent_environment = ctx.delegator().map(str::to_owned);
                if let Some(parent) = args.parent
                    && parent_environment.is_none()
                {
                    store::require_thread(tx, parent).await?;
                }
                let session = SavedSession {
                    desired: args.options,
                    selection: selection(args.placement.model, args.placement.thinking),
                    default_model,
                    ..SavedSession::default()
                };
                let thread = store::create_thread_record(
                    tx,
                    &NewThread {
                        id: args.child,
                        harness,
                        checkout: &checkout,
                        project: args.placement.project.as_deref(),
                        parent: args.parent,
                        parent_environment: parent_environment.as_deref(),
                        title: args.title.as_deref(),
                        session,
                    },
                )
                .await?;
                let run = if let Some(prompt) = &args.prompt {
                    if let Some(parent) = args.parent
                        && parent_environment.is_none()
                    {
                        let ids: Vec<String> = prompt.attachments().map(|item| item.id).collect();
                        attachments::share_attachments(tx, parent, thread, &ids).await?;
                    }
                    attachments::claim_prompt(tx, &ctx.principal.key(), thread, prompt).await?;
                    Some(runs::enqueue(tx, thread, NewRun::new(prompt)).await?)
                } else {
                    None
                };
                let launched = Launched { thread, run };
                if let Some(submission) = &submission {
                    submission.record(tx, thread, &launched).await?;
                }
                tx.after(move || {
                    ws.relist(thread);
                    if run.is_none() {
                        ws.prepare(thread);
                    } else {
                        ws.wake(thread);
                    }
                });
                Ok((launched, true))
            })
            .await
    }

    /// Queues an input, steering a running turn. Without a prompt, asks the
    /// agent to continue where it stopped.
    pub(crate) async fn send(
        self: &Arc<Self>,
        ctx: &CallCtx,
        mut args: SendInput,
    ) -> Result<Sent, Error> {
        let thread = args.thread;
        let key = args.request_id.take();
        let submission = key
            .map(|key| receipts::SEND.bind(ctx, key, &args))
            .transpose()?;
        let principal = ctx.principal.clone();
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                if let Some(submission) = &submission
                    && let Some(sent) = submission.replay_delivery(tx, Some(thread)).await?
                {
                    return Ok(sent);
                }
                let steer = runs::active_run_from(tx, thread).await?;
                if let Some(prompt) = &args.prompt {
                    attachments::claim_prompt(tx, &principal.key(), thread, prompt).await?;
                }
                let held = runs::take_held(tx, thread).await?;
                let (prompt, origin) = merge_held(&held, args.prompt);
                let prompt = &prompt;
                let run = runs::enqueue(
                    tx,
                    thread,
                    NewRun {
                        origin,
                        steers: steer,
                        ..NewRun::new(prompt)
                    },
                )
                .await?;
                let sent = Sent { run };
                if let Some(submission) = &submission {
                    submission.record(tx, thread, &sent).await?;
                }
                if let Some(active) = steer {
                    let __sqlx_arg50_0 = run.stored();
                    let __sqlx_arg50_1 = active.stored();
                    sqlx::query!(
                        "UPDATE runs SET steers = ?2 WHERE id = ?1",
                        __sqlx_arg50_0,
                        __sqlx_arg50_1,
                    )
                    .execute(&mut **tx)
                    .await?;
                    requests::withdraw_pending(tx, Some(active), Withdrawal::Steered).await?;
                }
                tx.after(move || {
                    ws.relist(thread);
                    ws.wake(thread);
                });
                Ok(sent)
            })
            .await
    }

    /// Fences a delivery before reporting it absent, or stops the child if
    /// the delivery reached its owner. A lost cancellation reply is retryable.
    pub(crate) async fn cancel_delivery(
        self: &Arc<Self>,
        ctx: CallCtx,
        input: CancelDelivery,
    ) -> Result<CancelledDelivery, Error> {
        let delegator = ctx.delegator().map(str::to_owned);
        let namespace = receipts::namespace(&ctx);
        let stop_key = input.request_id.clone();
        let launched = self
            .db
            .write(async move |tx| {
                let key = &input.request_id;
                let committed = match receipts::LAUNCH
                    .delivered(tx, &namespace, key, input.thread)
                    .await?
                {
                    Some(launched) => Some(launched),
                    None => receipts::SEND
                        .delivered(tx, &namespace, key, input.thread)
                        .await?
                        .map(|sent| Launched {
                            thread: input.thread,
                            run: Some(sent.run),
                        }),
                };
                let committed = if let Some(found) = committed
                    && let Some(child) = StoredThread::find(tx, found.thread).await?
                {
                    let binding = child.into_binding();
                    if binding.parent != Some(input.parent)
                        || binding.parent_environment.as_deref() != delegator.as_deref()
                    {
                        return Err(Error::invalid("delivery does not belong to this parent"));
                    }
                    Some(found)
                } else {
                    None
                };
                let __sqlx_arg51_0 = namespace;
                let __sqlx_arg51_1 = input.thread.stored();
                let __sqlx_arg51_2 = key.as_str();
                sqlx::query!(
                    "INSERT OR IGNORE INTO cancelled_deliveries (namespace, child, request_id)
                     VALUES (?1, ?2, ?3)",
                    __sqlx_arg51_0,
                    __sqlx_arg51_1,
                    __sqlx_arg51_2,
                )
                .execute(&mut **tx)
                .await?;
                Ok(committed)
            })
            .await?;
        if let Some(child) = launched {
            match self
                .stop(
                    &ctx,
                    StopThread {
                        thread: child.thread,
                        scope: StopScope::All,
                        request_id: Some(stop_key),
                    },
                )
                .await
            {
                Err(Error::NoThread(_)) => return Ok(CancelledDelivery { launched: None }),
                result => {
                    result?;
                }
            }
        }
        Ok(CancelledDelivery { launched })
    }

    /// Stops what `args.scope` covers, recording the stop intent for the
    /// running attempt. Returns once that intent is committed; the harness may
    /// still be ending its turn, which a thread watch or `thread.wait`
    /// observes.
    pub(crate) async fn stop(
        self: &Arc<Self>,
        ctx: &CallCtx,
        args: StopThread,
    ) -> Result<Stopped, Error> {
        let StopThread {
            thread,
            scope,
            request_id,
        } = args;
        let submission = request_id
            .map(|key| receipts::STOP.bind(ctx, key, &receipts::stop_input(thread, scope)))
            .transpose()?;
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                if let Some(submission) = &submission
                    && let Some(stopped) = submission.replay(tx).await?
                {
                    return Ok(stopped);
                }
                store::require_thread(tx, thread).await?;
                if let StopScope::Run { run } = scope
                    && runs::read_run(tx, thread, Some(run)).await?.is_none()
                {
                    return Err(Error::NoRun { thread, run });
                }
                let waiting = super::admission::waiting_group(tx, thread).await?;
                let cancellation = runs::cancel(tx, thread, scope).await?;
                if let Some(group) = waiting {
                    ws.wake_quota(tx, &group).await?;
                }
                let active = cancellation.active;
                if let Some(active) = active {
                    requests::withdraw_pending(tx, Some(active), Withdrawal::Cancelled).await?;
                }
                // A turn stop addresses the attempt that was running, not a
                // later queued run. Only when nothing was running does the
                // response fall back to the thread's latest run.
                let addressed = match scope {
                    StopScope::Run { run } => Some(run),
                    StopScope::Turn | StopScope::All => active,
                };
                let addressed = match addressed {
                    Some(run) => runs::read_run(tx, thread, Some(run)).await?,
                    None => runs::read_run(tx, thread, None).await?,
                };
                let stopped = match addressed {
                    Some(run) => Stopped {
                        run: Some(run.id),
                        state: Some(run.state),
                    },
                    None => Stopped {
                        run: None,
                        state: None,
                    },
                };
                if let Some(submission) = &submission {
                    submission.record(tx, thread, &stopped).await?;
                }
                let delegations =
                    scope == StopScope::All && delegations::stop_delegations_of(tx, thread).await?;
                tx.after(move || {
                    ws.wake(thread);
                    if delegations {
                        ws.delegations.notify_one();
                    }
                    ws.settled(thread);
                });
                Ok(stopped)
            })
            .await
    }

    /// Asks the worker to open the session again. The surfaced failure stays
    /// until an open succeeds, so a retry that crashes or fails remains
    /// actionable.
    pub(crate) async fn retry_setup(self: &Arc<Self>, thread: ThreadId) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                store::require_thread(tx, thread).await?;
                tx.after(move || ws.prepare(thread));
                Ok(())
            })
            .await
    }

    /// Starts a held queue now instead of waiting for the next input.
    pub(crate) async fn release_queue(self: &Arc<Self>, thread: ThreadId) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                runs::release(tx, thread).await?;
                tx.after(move || {
                    ws.relist(thread);
                    ws.wake(thread);
                });
                Ok(())
            })
            .await
    }

    pub(super) async fn update(
        self: &Arc<Self>,
        args: UpdateThread,
    ) -> Result<ThreadUpdated, Error> {
        let UpdateThread {
            thread,
            title,
            project,
        } = args;
        let changes = threads::Changes { title, project };
        let ws = Arc::clone(self);
        let (current, updated) = self
            .db
            .write(async move |tx| {
                let record = StoredThread::require(tx, thread).await?;
                let in_worktree = record.worktree.is_some();
                let current = record.metadata();
                if let Patch::Set(project) = &changes.project {
                    projects::StoredProject::require(tx, project).await?;
                }
                let harness = record.saved_session().title;
                let prompt = match changes.title {
                    Patch::Clear => runs::replay_prompts(tx, thread, false)
                        .await?
                        .pop()
                        .map(|turn| turn.prompt),
                    _ => None,
                };
                let updated = threads::update(
                    current.clone(),
                    in_worktree,
                    changes,
                    threads::Derivable {
                        harness: harness.as_deref(),
                        prompt: prompt.as_deref(),
                    },
                )?;
                store::save_metadata(tx, thread, &updated).await?;
                let title = match &updated.title {
                    threads::Title::User(title) if updated.title != current.title => {
                        Some(title.clone())
                    }
                    _ => None,
                };
                tx.after(move || {
                    ws.relist(thread);
                    if let Some(title) = title {
                        ws.post(thread, ThreadMsg::Title(title));
                    }
                });
                Ok((current, updated))
            })
            .await?;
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
        let (binding, removal) = if remove_worktree {
            let path = self
                .db
                .read(async move |db| {
                    StoredThread::require(db, thread)
                        .await?
                        .into_binding()
                        .checkout
                        .worktree
                        .ok_or_else(|| Error::invalid("the thread runs in no worktree"))
                })
                .await?;
            if !worktree::managed(&self.worktrees, &path).await {
                return Err(placement::Rejection::Unmanaged(path).into());
            }
            let owned = path.clone();
            let ws = Arc::clone(self);
            let (reply, closed) = oneshot::channel();
            self.db
                .write(async move |tx| {
                    let binding = StoredThread::require(tx, thread).await?.into_binding();
                    if binding.checkout.worktree.as_deref() != Some(owned.as_str()) {
                        return Err(threads::Rejection::Moved.into());
                    }
                    runs::require_idle(tx, thread).await?;
                    Self::require_unused(tx, &owned, Some(thread)).await?;
                    git::reserve_removal(tx, &owned, false).await?;
                    tx.after(move || ws.post(thread, ThreadMsg::Close(reply)));
                    Ok(())
                })
                .await?;
            let prepared = async {
                closed.await.map_err(|_| worker_closed())?;
                let token = worktree::prepare_release(&path, false).await?;
                let binding = self
                    .delete_record(thread, Some((path.clone(), token.clone())))
                    .await?;
                Ok::<_, Error>((binding, Some((path.clone(), token))))
            }
            .await;
            match prepared {
                Ok(deleted) => deleted,
                Err(error) => {
                    self.clear_removal(&path).await?;
                    return Err(error);
                }
            }
        } else {
            (self.delete_record(thread, None).await?, None)
        };
        self.housekeep(&binding, Housekeeping::Delete);
        if let Err(error) = tokio::fs::remove_dir_all(self.attachment_dir(thread)).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%thread, error = &error as &dyn std::error::Error, "removing materialized thread attachments");
        }
        if let Some((path, token)) = removal {
            self.finish_removal(&path, &token, false).await?;
        }
        Ok(())
    }

    async fn delete_record(
        self: &Arc<Self>,
        thread: ThreadId,
        release: Option<(String, String)>,
    ) -> Result<store::Binding, Error> {
        // A removal already closed the session before marking the checkout.
        let wait_for_close = release.is_none();
        let (reply, closed) = oneshot::channel();
        let ws = Arc::clone(self);
        let binding = self
            .db
            .write(async move |tx| {
                let binding = StoredThread::require(tx, thread).await?.into_binding();
                if let Some((path, token)) = release {
                    // A send can queue work while the removal is being
                    // prepared.
                    runs::require_idle(tx, thread).await?;
                    git::arm_removal(tx, &path, &token).await?;
                } else if git::thread_checkout_removing(tx, thread).await? {
                    return Err(viz_git::Error::Busy.into());
                }
                delegations::release_delegations_of(tx, thread).await?;
                let waiting = super::admission::waiting_group(tx, thread).await?;
                let waiters = match runs::active_run_from(tx, thread).await? {
                    Some(run) => super::admission::released(tx, run).await?,
                    None => Vec::new(),
                };
                let __sqlx_arg52_0 = thread.stored();
                sqlx::query!("DELETE FROM threads WHERE id = ?1", __sqlx_arg52_0,)
                    .execute(&mut **tx)
                    .await?;
                if let Some(group) = waiting {
                    ws.wake_quota(tx, &group).await?;
                }
                tx.after_views(move |views| {
                    for waiter in waiters {
                        ws.wake(waiter);
                    }
                    ws.post(thread, ThreadMsg::Close(reply));
                    views.remove(thread);
                    ws.settled(thread);
                    ws.delegations.notify_one();
                });
                Ok(binding)
            })
            .await?;
        if wait_for_close {
            closed.await.map_err(|_| worker_closed())?;
        }
        Ok(binding)
    }
}

/// The input a send runs: inputs an interrupt held, oldest first, then the
/// new one. A send without a prompt releases held inputs as they are, or
/// asks the agent to continue when none are held.
fn merge_held(held: &[Prompt], prompt: Option<Prompt>) -> (Prompt, Origin) {
    if held.is_empty() {
        return prompt.map_or_else(
            || (Prompt::new(runs::RESUME_PROMPT), Origin::Resume),
            |prompt| (prompt, Origin::Prompt),
        );
    }
    let mut merged = Prompt::default();
    for input in held.iter().chain(&prompt) {
        merged.append(input);
    }
    (merged, Origin::Prompt)
}
