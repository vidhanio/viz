//! Thread lifetime, persisted records, triage, and state projection.
//!
//! A thread is the durable unit around one harness conversation. Its row owns
//! the project, checkout, lifecycle, session, and metadata; runs, requests,
//! transcripts, and attachments name it. Harness and Git effects run on either
//! side of the commit as required by their ownership.

use std::{
    cmp::Reverse,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use sqlx::SqliteConnection;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use viz_protocol::{
    Attention, CancelDelivery, CancelledDelivery, ConfigOption, HarnessRequestId, LaunchThread,
    Launched, Lifecycle, OptionChange, OptionRole, OptionValue, Patch, Prompt, QueuedInputSummary,
    RequestBody, RequestBodyView, RunId, RunRequest, RunStatus, SendInput, Sent, Shelf, Standing,
    StopScope, StopThread, Stopped, ThreadId, ThreadState, ThreadStatus, ThreadSummary,
    ThreadUpdated, ThreadWorktree, TriageAction, TriageThread, Triaged, UpdateThread, Withdrawal,
    limits,
};

use super::{
    OpenError, Workspace, blobs, canonical, delegations,
    git::{self, Placement},
    json, now, projects, receipts, requests,
    runs::{self, NewRun, Origin},
    supervisor::{ThreadMsg, supervisor_closed},
    transcript::{serialized_len, truncate_owned},
};
use crate::{
    acp::{Desired, Housekeeping, Selection},
    error::Error,
    rpc::CallCtx,
    wire::{AttachmentCapabilities, CapacityWait, Command, SetupFailure, Usage},
    workspace::StoredId,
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
    #[expect(
        clippy::too_many_lines,
        reason = "launch resolves worktree, scratch, and request before committing the thread"
    )]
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
        let placed = parent.as_ref().map(|(binding, within)| Placed {
            project: binding.project.as_deref(),
            checkout: &binding.checkout,
            within: *within,
        });
        if args.placement.worktree.is_none()
            && let Some(placed) = placed
        {
            let named = args.placement.project.clone();
            match child(named.as_deref(), Some(placed)) {
                PlacementChoice::Parent(checkout) => {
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
                PlacementChoice::Project(project) => {
                    args.placement.project = Some(project.to_owned());
                }
                PlacementChoice::Default => {}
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
        let (project, source) = child_worktree(named.as_deref(), placed)?;
        let (project, source) = (project.to_owned(), source.to_owned());
        args.placement.project = Some(project.clone());
        let title = args
            .title
            .clone()
            .unwrap_or_else(|| from_prompt(args.prompt.as_ref().map_or("", |prompt| &prompt.text)));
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
                    git::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result.map(|(launched, _)| launched)
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Applies the named project's defaults to `args`; see
    /// [`launch_defaults`](projects::launch_defaults).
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
        Ok(projects::launch_defaults(args, preferences))
    }

    /// Records a launched thread, or returns the thread an earlier request
    /// with the same ID launched (with `false`).
    #[expect(
        clippy::too_many_arguments,
        reason = "the launch inputs are the request independent choices"
    )]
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
                || from_prompt(args.prompt.as_ref().map_or("", |prompt| &prompt.text)),
                str::to_owned,
            );
            Some(self.prepare_scratch(&title).await?)
        } else {
            None
        };
        self.launch_tx(ctx, args, submission, default_model, placement, scratch)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "the launch transaction writes thread, run, and request together"
    )]
    async fn launch_tx(
        self: &Arc<Self>,
        ctx: CallCtx,
        args: LaunchThread,
        submission: Option<receipts::Submission<Launched>>,
        default_model: Option<String>,
        placement: Option<&Placement>,
        scratch: Option<PreparedScratch>,
    ) -> Result<(Launched, bool), Error> {
        let placement_checkout = placement.map(|placement| placement.checkout.clone());

        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                if let Some(submission) = &submission
                    && let Some(found) = submission.replay_delivery(tx, args.child).await?
                {
                    return Ok((found, false));
                }
                validate_title(args.title.as_deref())?;
                let (harness, _) = ws.harness(args.placement.harness.as_deref())?;
                let checkout = match (placement_checkout, scratch) {
                    (Some(checkout), _) => checkout,
                    (None, Some(scratch)) => Checkout {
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
                        Checkout {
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
                    require_thread(tx, parent).await?;
                }
                let session = SavedSession {
                    desired: args.options,
                    selection: selection(args.placement.model, args.placement.thinking),
                    default_model,
                    ..SavedSession::default()
                };
                let thread = create_thread_record(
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
                        blobs::share_attachments(tx, parent, thread, &ids).await?;
                    }
                    blobs::claim_prompt(tx, &ctx.principal.key(), thread, prompt).await?;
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
                    blobs::claim_prompt(tx, &principal.key(), thread, prompt).await?;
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
    #[expect(
        clippy::too_many_lines,
        reason = "cancellation reconciles delivered, pending, and queued inputs"
    )]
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
    #[expect(
        clippy::too_many_lines,
        reason = "stop scopes run, queue, and delegation decisions in one verdict"
    )]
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
                require_thread(tx, thread).await?;
                if let StopScope::Run { run } = scope
                    && runs::read_run(tx, thread, Some(run)).await?.is_none()
                {
                    return Err(Error::NoRun { thread, run });
                }
                let waiting = runs::waiting_group(tx, thread).await?;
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

    /// Asks the supervisor to open the session again. The surfaced failure
    /// stays until an open succeeds, so a retry that crashes or fails remains
    /// actionable.
    pub(crate) async fn retry_setup(self: &Arc<Self>, thread: ThreadId) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                require_thread(tx, thread).await?;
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

    pub(crate) async fn update(
        self: &Arc<Self>,
        args: UpdateThread,
    ) -> Result<ThreadUpdated, Error> {
        let UpdateThread {
            thread,
            title,
            project,
        } = args;
        let changes = Changes { title, project };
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
                    Patch::Keep | Patch::Set(_) => None,
                };
                let updated = update(
                    current.clone(),
                    in_worktree,
                    changes,
                    Derivable {
                        harness: harness.as_deref(),
                        prompt: prompt.as_deref(),
                    },
                )?;
                save_metadata(tx, thread, &updated).await?;
                let title = match &updated.title {
                    Title::User(title) if updated.title != current.title => Some(title.clone()),
                    Title::User(_) | Title::Derived(_) => None,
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
        Ok(thread_updated(&current, &updated))
    }

    /// Deletes a thread, and with `remove_worktree` the clean worktree viz
    /// created for it once its harness has stopped. Runs as a tracked job so
    /// a committed deletion always goes on to remove the worktree.
    pub(crate) async fn delete(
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

    #[expect(
        clippy::too_many_lines,
        reason = "deletion releases checkouts, delegations, runs, and rows together"
    )]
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
            if !git::managed(&self.worktrees, &path).await {
                return Err(PlacementRejection::Unmanaged(path).into());
            }
            let owned = path.clone();
            let ws = Arc::clone(self);
            let (reply, closed) = oneshot::channel();
            self.db
                .write(async move |tx| {
                    let binding = StoredThread::require(tx, thread).await?.into_binding();
                    if binding.checkout.worktree.as_deref() != Some(owned.as_str()) {
                        return Err(TitleRejection::Moved.into());
                    }
                    runs::require_idle(tx, thread).await?;
                    Self::require_unused(tx, &owned, Some(thread)).await?;
                    git::reserve_removal(tx, &owned, false).await?;
                    tx.after(move || ws.post(thread, ThreadMsg::Close(reply)));
                    Ok(())
                })
                .await?;
            let prepared = async {
                closed.await.map_err(|error| {
                    tracing::debug!(%error, "the thread supervisor stopped before releasing its checkout");
                    supervisor_closed()
                })?;
                let token = git::prepare_release(&path, false).await?;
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
    ) -> Result<Binding, Error> {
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
                let waiting = runs::waiting_group(tx, thread).await?;
                let waiters = match runs::active_run_from(tx, thread).await? {
                    Some(run) => runs::released(tx, run).await?,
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
            closed.await.map_err(|error| {
                tracing::debug!(%error, "the thread supervisor stopped before releasing its checkout");
                supervisor_closed()
            })?;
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

/// Why a thread continues in a new session whose first prompt carries its
/// earlier turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::workspace) enum Handoff {
    /// It moved away from this directory. Harnesses differ in whether a
    /// restored session follows a new one.
    Moved { from: String },
    /// The harness could not reopen the thread's session.
    Reopened,
}

/// An accepted configuration batch, pending until its thread task reports the
/// outcome.
#[derive(Debug, Serialize, Deserialize)]
pub(in crate::workspace) struct Configuration {
    pub id: Uuid,
    pub changes: Vec<OptionChange>,
}

/// What the server keeps about a thread's ACP session.
///
/// The harness's options and commands are a cache of what it last reported;
/// one this version cannot read is dropped and reported again when the session
/// opens, rather than making the thread unreadable.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::workspace) struct SavedSession {
    pub(in crate::workspace) session_id: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub(in crate::workspace) options: Vec<ConfigOption>,
    #[serde(deserialize_with = "or_default")]
    pub(in crate::workspace) commands: Vec<Command>,
    pub(in crate::workspace) desired: Desired,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(in crate::workspace) configurations: Vec<Configuration>,
    pub(in crate::workspace) images: bool,
    #[serde(deserialize_with = "or_default")]
    pub(in crate::workspace) usage: Option<Usage>,
    /// The harness's latest title for the session.
    pub(in crate::workspace) title: Option<String>,
    pub(in crate::workspace) selection: Option<Selection>,
    /// The project's default model when the thread launched. A new session
    /// applies it in place of the harness's configured model, below every
    /// explicit choice; see `launch_defaults`.
    pub(in crate::workspace) default_model: Option<String>,
    /// The earlier turns the next prompt must carry, and why.
    pub(in crate::workspace) handoff: Option<Handoff>,
}

impl SavedSession {
    /// The raw model id the thread last chose, if any. The `threads.model`
    /// column is the display label, so quota groups must resolve this instead.
    pub(in crate::workspace) fn model(&self) -> Option<&str> {
        self.options
            .iter()
            .find(|option| option.role() == OptionRole::Model)
            .and_then(|option| match &option.value {
                OptionValue::Select(value) => Some(value.as_str()),
                OptionValue::Boolean(_) => None,
            })
            .or_else(|| {
                self.selection
                    .as_ref()
                    .and_then(|selection| selection.model.as_deref())
            })
            .or_else(|| {
                self.desired.get("model").and_then(|value| match value {
                    OptionValue::Select(value) => Some(value.as_str()),
                    OptionValue::Boolean(_) => None,
                })
            })
            .or(self.default_model.as_deref())
    }
}

/// Reads a cached value, or its default when this version cannot.
pub(in crate::workspace) fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[derive(Debug)]
pub(in crate::workspace) struct Binding {
    pub(in crate::workspace) harness: String,
    pub(in crate::workspace) checkout: Checkout,
    pub(in crate::workspace) project: Option<String>,
    pub(in crate::workspace) parent: Option<ThreadId>,
    pub(in crate::workspace) parent_environment: Option<String>,
    pub(in crate::workspace) session: SavedSession,
}

/// A change of metadata as reported to the client.
pub(in crate::workspace) fn thread_updated(prior: &Metadata, next: &Metadata) -> ThreadUpdated {
    ThreadUpdated {
        title: next.title().to_owned(),
        project: next.project.clone(),
        prior_title: prior.title().to_owned(),
        prior_project: prior.project.clone(),
    }
}

pub(in crate::workspace) async fn save_metadata(
    db: &mut SqliteConnection,
    thread: ThreadId,
    metadata: &Metadata,
) -> Result<(), Error> {
    let (title, user) = match &metadata.title {
        Title::Derived(title) => (title, false),
        Title::User(title) => (title, true),
    };
    let __sqlx_arg91_0 = thread.stored();
    let __sqlx_arg91_1 = title;
    let __sqlx_arg91_2 = user;
    let __sqlx_arg91_3 = metadata.project.as_deref();
    sqlx::query!(
        "UPDATE threads SET title = ?2, user_title = ?3, project = ?4 WHERE id = ?1",
        __sqlx_arg91_0,
        __sqlx_arg91_1,
        __sqlx_arg91_2,
        __sqlx_arg91_3,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// One row of `threads`.
#[derive(Debug)]
pub(in crate::workspace) struct StoredThread {
    pub(in crate::workspace) id: ThreadId,
    pub(in crate::workspace) title: String,
    pub(in crate::workspace) user_title: bool,
    pub(in crate::workspace) harness: String,
    pub(in crate::workspace) cwd: String,
    pub(in crate::workspace) project: Option<String>,
    pub(in crate::workspace) worktree: Option<String>,
    parent: Option<ThreadId>,
    parent_environment: Option<String>,
    lifecycle: Lifecycle,
    pub(in crate::workspace) updated_at: i64,
    session: String,
    pub(in crate::workspace) model: Option<String>,
    pub(in crate::workspace) thinking: Option<String>,
    /// Why setup failed, as JSON. Its presence is the failure flag.
    setup_failure: Option<String>,
    pub(in crate::workspace) last_input_at: Option<i64>,
    /// The quota group this thread is waiting on, if it has asked for a slot
    /// and not yet started.
    capacity_group: Option<String>,
    branch: Option<String>,
}

/// The raw row shape before ids and lifecycles are decoded.
#[derive(Debug, sqlx::FromRow)]
struct ThreadRow {
    id: Vec<u8>,
    title: String,
    user_title: i64,
    harness: String,
    cwd: String,
    project: Option<String>,
    worktree: Option<String>,
    parent: Option<Vec<u8>>,
    parent_environment: Option<String>,
    archived: i64,
    unread: i64,
    updated_at: i64,
    session: String,
    model: Option<String>,
    thinking: Option<String>,
    settled_at: Option<i64>,
    last_input_at: Option<i64>,
    setup_failure: Option<String>,
    capacity_group: Option<String>,
    branch: Option<String>,
}

impl ThreadRow {
    fn into_stored(self) -> Result<StoredThread, Error> {
        Ok(StoredThread {
            id: ThreadId::from_stored(&self.id)?,
            title: self.title,
            user_title: self.user_title != 0,
            harness: self.harness,
            cwd: self.cwd,
            project: self.project,
            worktree: self.worktree,
            parent: self
                .parent
                .as_deref()
                .map(ThreadId::from_stored)
                .transpose()?,
            parent_environment: self.parent_environment,
            lifecycle: Lifecycle {
                standing: self
                    .settled_at
                    .map_or(Standing::Open, |at| Standing::Settled { at }),
                archived: self.archived != 0,
                unread: self.unread != 0,
            },
            updated_at: self.updated_at,
            session: self.session,
            model: self.model,
            thinking: self.thinking,
            setup_failure: self.setup_failure,
            last_input_at: self.last_input_at,
            capacity_group: self.capacity_group,
            branch: self.branch,
        })
    }
}

impl StoredThread {
    pub(in crate::workspace) async fn find(
        db: &mut SqliteConnection,
        id: ThreadId,
    ) -> Result<Option<Self>, Error> {
        let __sqlx_arg92_0 = id.stored();
        let row = sqlx::query_as!(
            ThreadRow,
            "SELECT id, title, user_title, harness, cwd, project, worktree, parent,
                    parent_environment, archived, unread, updated_at, session, model, thinking,
                    settled_at, last_input_at, setup_failure, capacity_group,
                    (SELECT branch FROM checkouts WHERE path = threads.worktree) AS branch
             FROM threads WHERE id = ?1",
            __sqlx_arg92_0,
        )
        .fetch_optional(db)
        .await?;
        row.map(ThreadRow::into_stored).transpose()
    }

    pub(crate) async fn require(db: &mut SqliteConnection, id: ThreadId) -> Result<Self, Error> {
        Self::find(db, id).await?.ok_or(Error::NoThread(id))
    }

    /// Whether setup failed and has not succeeded since.
    pub(in crate::workspace) const fn setup_failed(&self) -> bool {
        self.setup_failure.is_some()
    }

    /// The recorded setup failure, decoded from its column.
    fn setup_failure(&self) -> Result<Option<SetupFailure>, Error> {
        self.setup_failure
            .as_deref()
            .map(super::from_json)
            .transpose()
    }

    pub(in crate::workspace) fn lifecycle(&self) -> Lifecycle {
        self.lifecycle.clone()
    }

    pub(in crate::workspace) fn metadata(&self) -> Metadata {
        Metadata {
            title: if self.user_title {
                Title::User(self.title.clone())
            } else {
                Title::Derived(self.title.clone())
            },
            project: self.project.clone(),
        }
    }

    pub(in crate::workspace) fn saved_session(&self) -> SavedSession {
        decode_session(self.id, &self.session)
    }

    pub(in crate::workspace) fn worktree(&self) -> Option<ThreadWorktree> {
        self.worktree.as_ref().map(|path| ThreadWorktree {
            path: path.clone(),
            branch: self.branch.clone(),
        })
    }

    pub(in crate::workspace) fn into_binding(self) -> Binding {
        Binding {
            session: decode_session(self.id, &self.session),
            harness: self.harness,
            checkout: Checkout {
                cwd: self.cwd,
                worktree: self.worktree,
            },
            project: self.project,
            parent: self.parent,
            parent_environment: self.parent_environment,
        }
    }

    fn into_summary(self, activity: StoredActivity) -> ThreadRecord {
        let lifecycle = self.lifecycle();
        let (activity, status) = activity.into_activity(&self);
        ThreadRecord {
            summary: ThreadSummary {
                id: self.id,
                title: self.title,
                parent: self.parent,
                parent_environment: self.parent_environment,
                project: self.project,
                worktree: self.worktree.map(|path| ThreadWorktree {
                    path,
                    branch: self.branch,
                }),
                harness_name: String::new(),
                harness: self.harness,
                status,
                shelf: shelf(&lifecycle, &activity),
                attention: attention(&lifecycle, &activity),
                waiting_on: activity.waiting_on,
                last_input_at: activity.last_input_at,
                updated_at: activity.updated_at,
                model: self.model,
                thinking: self.thinking,
                lifecycle,
            },
            activity,
        }
    }
}

/// The raw model id in a persisted session row, for admission queries that do
/// not need the rest of the thread.
pub(in crate::workspace) fn session_model(thread: ThreadId, text: &str) -> Option<String> {
    decode_session(thread, text).model().map(str::to_owned)
}

/// A session this version cannot read at all starts over: the harness reports
/// its options again, and the thread hands its history to a new session.
fn decode_session(thread: ThreadId, text: &str) -> SavedSession {
    serde_json::from_str(text).unwrap_or_else(|error| {
        tracing::warn!(%thread, error = &error as &dyn std::error::Error, "discarding an unreadable saved session");
        SavedSession {
            handoff: Some(Handoff::Reopened),
            ..SavedSession::default()
        }
    })
}

pub(in crate::workspace) async fn pending_configurations(
    db: &mut SqliteConnection,
) -> Result<Vec<(ThreadId, Uuid)>, Error> {
    let rows = sqlx::query!(
        "SELECT id, session FROM threads
         WHERE json_array_length(session, '$.configurations') > 0",
    )
    .fetch_all(db)
    .await?;
    let mut pending = Vec::new();
    for row in rows {
        let thread = ThreadId::from_stored(&row.id)?;
        let saved = decode_session(thread, &row.session);
        pending.extend(
            saved
                .configurations
                .into_iter()
                .map(|batch| (thread, batch.id)),
        );
    }
    Ok(pending)
}

pub(in crate::workspace) async fn thread_exists(
    db: &mut SqliteConnection,
    id: ThreadId,
) -> Result<bool, Error> {
    let __sqlx_arg93_0 = id.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM threads WHERE id = ?1) != 0",
        __sqlx_arg93_0,
    )
    .fetch_one(db)
    .await?
        != 0)
}

pub(crate) async fn require_thread(db: &mut SqliteConnection, id: ThreadId) -> Result<(), Error> {
    if thread_exists(db, id).await? {
        Ok(())
    } else {
        Err(Error::NoThread(id))
    }
}

pub(in crate::workspace) async fn save_session(
    db: &mut SqliteConnection,
    thread: ThreadId,
    session: &SavedSession,
) -> Result<(), Error> {
    let __sqlx_arg94_0 = thread.stored();
    let __sqlx_arg94_1 = json(session)?;
    sqlx::query!(
        "UPDATE threads SET session = ?2 WHERE id = ?1",
        __sqlx_arg94_0,
        __sqlx_arg94_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Records activity on a thread now, moving its lifecycle as `change` says.
pub(in crate::workspace) async fn touch(
    db: &mut SqliteConnection,
    thread: ThreadId,
    change: impl FnOnce(&Lifecycle) -> Lifecycle,
) -> Result<(), Error> {
    let current = StoredThread::require(db, thread).await?.lifecycle();
    save_lifecycle(db, thread, &change(&current)).await?;
    let __sqlx_arg95_0 = thread.stored();
    let __sqlx_arg95_1 = now();
    sqlx::query!(
        "UPDATE threads SET updated_at = ?2 WHERE id = ?1",
        __sqlx_arg95_0,
        __sqlx_arg95_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::workspace) async fn save_lifecycle(
    db: &mut SqliteConnection,
    thread: ThreadId,
    lifecycle: &Lifecycle,
) -> Result<(), Error> {
    let settled_at = match lifecycle.standing {
        Standing::Open => None,
        Standing::Settled { at } => Some(at),
    };
    let __sqlx_arg96_0 = thread.stored();
    let __sqlx_arg96_1 = settled_at;
    let __sqlx_arg96_2 = lifecycle.archived;
    let __sqlx_arg96_3 = lifecycle.unread;
    sqlx::query!(
        "UPDATE threads SET settled_at = ?2, archived = ?3, unread = ?4 WHERE id = ?1",
        __sqlx_arg96_0,
        __sqlx_arg96_1,
        __sqlx_arg96_2,
        __sqlx_arg96_3,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::workspace) async fn set_title(
    db: &mut SqliteConnection,
    thread: ThreadId,
    title: &str,
) -> Result<(), Error> {
    let __sqlx_arg97_0 = thread.stored();
    let __sqlx_arg97_1 = title;
    sqlx::query!(
        "UPDATE threads SET title = ?2 WHERE id = ?1",
        __sqlx_arg97_0,
        __sqlx_arg97_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Records why setup failed. The detail's presence is the thread's failure
/// state.
pub(in crate::workspace) async fn record_setup_failure(
    db: &mut SqliteConnection,
    thread: ThreadId,
    failure: &SetupFailure,
) -> Result<(), Error> {
    let __sqlx_arg98_0 = thread.stored();
    let __sqlx_arg98_1 = json(failure)?;
    sqlx::query!(
        "UPDATE threads SET setup_failure = ?2 WHERE id = ?1",
        __sqlx_arg98_0,
        __sqlx_arg98_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Marks a thread read, returning whether it was unread.
pub(in crate::workspace) async fn mark_read(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    require_thread(db, thread).await?;
    let __sqlx_arg99_0 = thread.stored();
    Ok(sqlx::query!(
        "UPDATE threads SET unread = 0 WHERE id = ?1 AND unread = 1",
        __sqlx_arg99_0,
    )
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

pub(crate) async fn thread_cwd(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<String, Error> {
    let __sqlx_arg100_0 = thread.stored();
    sqlx::query_scalar!("SELECT cwd FROM threads WHERE id = ?1", __sqlx_arg100_0,)
        .fetch_optional(db)
        .await?
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) struct NewThread<'a> {
    pub(in crate::workspace) id: Option<ThreadId>,
    pub(in crate::workspace) harness: &'a str,
    pub(in crate::workspace) checkout: &'a Checkout,
    pub(in crate::workspace) project: Option<&'a str>,
    pub(in crate::workspace) parent: Option<ThreadId>,
    pub(in crate::workspace) parent_environment: Option<&'a str>,
    pub(in crate::workspace) title: Option<&'a str>,
    pub(in crate::workspace) session: SavedSession,
}

pub(in crate::workspace) async fn create_thread_record(
    db: &mut SqliteConnection,
    new: &NewThread<'_>,
) -> Result<ThreadId, Error> {
    git::admit_checkout(db, new.checkout).await?;
    let id = new.id.unwrap_or_else(ThreadId::new);
    let __sqlx_arg101_0 = id.stored();
    let __sqlx_arg101_1 = new.title.unwrap_or_default();
    let __sqlx_arg101_2 = new.title.is_some();
    let __sqlx_arg101_3 = new.harness;
    let __sqlx_arg101_4 = new.checkout.cwd.as_str();
    let __sqlx_arg101_5 = new.project;
    let __sqlx_arg101_6 = new.checkout.worktree.as_deref();
    let __sqlx_arg101_7 = new.parent.map(StoredId::stored);
    let __sqlx_arg101_8 = new.parent_environment;
    let __sqlx_arg101_9 = json(&new.session)?;
    let __sqlx_arg101_10 = now();
    sqlx::query!(
        "INSERT INTO threads (id, title, user_title, harness, cwd, project, worktree, parent,
            parent_environment, session, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        __sqlx_arg101_0,
        __sqlx_arg101_1,
        __sqlx_arg101_2,
        __sqlx_arg101_3,
        __sqlx_arg101_4,
        __sqlx_arg101_5,
        __sqlx_arg101_6,
        __sqlx_arg101_7,
        __sqlx_arg101_8,
        __sqlx_arg101_9,
        __sqlx_arg101_10,
    )
    .execute(db)
    .await?;
    Ok(id)
}

/// Persisted summary and the activity used to sort it.
pub(in crate::workspace) struct ThreadRecord {
    pub(in crate::workspace) summary: ThreadSummary,
    pub(in crate::workspace) activity: Activity,
}

pub(in crate::workspace) async fn thread_rows(
    db: &mut SqliteConnection,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<Vec<ThreadRecord>, Error> {
    let mut activities = activities(db, None, archived, project).await?;
    let __sqlx_arg102_0 = archived;
    let __sqlx_arg102_1 = project;
    let rows = sqlx::query_as!(
        ThreadRow,
        "SELECT id, title, user_title, harness, cwd, project, worktree, parent,
                parent_environment, archived, unread, updated_at, session, model, thinking,
                settled_at, last_input_at, setup_failure, capacity_group,
                (SELECT branch FROM checkouts WHERE path = threads.worktree) AS branch
         FROM threads
         WHERE (?1 IS NULL OR archived = ?1) AND (?2 IS NULL OR project = ?2)",
        __sqlx_arg102_0,
        __sqlx_arg102_1,
    )
    .fetch_all(db)
    .await?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let record = row.into_stored()?;
        let activity = activities
            .remove(&record.id)
            .ok_or_else(|| Error::corrupt("missing thread activity"))?;
        records.push(record.into_summary(activity));
    }
    Ok(records)
}

/// Reads one thread's summary in constant queries for incremental deltas.
pub(in crate::workspace) async fn thread_row(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<ThreadRecord>, Error> {
    let Some(record) = StoredThread::find(db, thread).await? else {
        return Ok(None);
    };
    let activity = activity(db, thread).await?;
    Ok(Some(record.into_summary(activity)))
}

/// Reads persisted thread state within the caller's snapshot.
pub(in crate::workspace) async fn state_row(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<ThreadState, Error> {
    let record = StoredThread::require(db, thread).await?;
    let session = record.saved_session();
    let projected = super::sessions::projected_options(db, &record.harness, &session).await?;
    let status = runs::read_status(db, thread, record.setup_failed()).await?;
    let requests = requests::pending_requests(db, thread).await?;
    let queue = runs::read_queue(db, thread).await?;
    let held = !queue.is_empty() && runs::is_held(db, thread).await?;
    let setup_failure = record.setup_failure()?;
    Ok(ThreadState {
        harness: record.harness,
        project: record.project,
        worktree: record.worktree.map(|path| ThreadWorktree {
            path,
            branch: record.branch,
        }),
        cwd: record.cwd,
        status,
        options: projected.unwrap_or(session.options),
        commands: session.commands,
        attachments: AttachmentCapabilities {
            images: session.images,
        },
        usage: session.usage,
        live: None,
        requests,
        requests_next: None,
        queue: queue.into_iter().map(Into::into).collect(),
        queue_next: None,
        held,
        setup_failure,
        capacity: record.capacity_group.map(|group| CapacityWait { group }),
    })
}

pub(super) struct StoredActivity {
    working: bool,
    last: Option<RunStatus>,
    waiting_on: u32,
    awaiting_question: bool,
}

impl StoredActivity {
    pub(super) fn into_activity(self, thread: &StoredThread) -> (Activity, ThreadStatus) {
        let status = status(self.working, thread.setup_failed(), self.last);
        (
            Activity {
                working: self.working,
                failed: status == ThreadStatus::Failed,
                awaiting_question: self.awaiting_question,
                waiting_on: self.waiting_on,
                updated_at: thread.updated_at,
                last_input_at: thread.last_input_at,
            },
            status,
        )
    }
}

/// Reads every listed thread's activity in one query, counting the tasks each
/// thread delegated that are still running.
pub(super) async fn activities(
    db: &mut SqliteConnection,
    thread: Option<ThreadId>,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<HashMap<ThreadId, StoredActivity>, Error> {
    let __sqlx_arg90_0 = thread.map(StoredId::stored);
    let __sqlx_arg90_1 = archived;
    let __sqlx_arg90_2 = project;
    let rows = sqlx::query!(
        "SELECT t.id,
            EXISTS (SELECT 1 FROM pending_runs AS p WHERE p.thread = t.id)
                AS \"working!: bool\",
            (SELECT status FROM runs WHERE thread = t.id AND end_entry IS NOT NULL
                ORDER BY end_entry DESC LIMIT 1) AS last,
            (SELECT count(DISTINCT child) FROM delegated_runs
                WHERE parent = t.id AND status IN ('pending', 'running'))
                AS \"waiting_on!: i64\",
            EXISTS (SELECT 1 FROM run_requests WHERE thread = t.id AND pending = 1)
                AS \"awaiting_question!: bool\"
         FROM threads AS t
         WHERE (?1 IS NULL OR t.id = ?1)
           AND (?2 IS NULL OR t.archived = ?2)
           AND (?3 IS NULL OR t.project = ?3)",
        __sqlx_arg90_0,
        __sqlx_arg90_1,
        __sqlx_arg90_2,
    )
    .fetch_all(db)
    .await?;
    let mut activities = HashMap::with_capacity(rows.len());
    for row in rows {
        let id = ThreadId::from_stored(&row.id)?;
        let last = row.last.as_deref().map(runs::decode_status).transpose()?;
        activities.insert(
            id,
            StoredActivity {
                working: row.working,
                last,
                waiting_on: u32::try_from(row.waiting_on).unwrap_or(u32::MAX),
                awaiting_question: row.awaiting_question,
            },
        );
    }
    Ok(activities)
}

pub(super) async fn activity(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<StoredActivity, Error> {
    activities(db, Some(thread), None, None)
        .await?
        .remove(&thread)
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) async fn lifecycle(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<(Lifecycle, Activity), Error> {
    let record = StoredThread::require(db, thread).await?;
    let (activity, _) = activity(db, thread).await?.into_activity(&record);
    Ok((record.lifecycle(), activity))
}

/// A queued or running input takes precedence over setup and prior run
/// failures.
#[must_use]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "open-run and setup-failed are independent facts that decide one status"
)]
pub(crate) const fn status(
    open_run: bool,
    setup_failed: bool,
    last_end: Option<RunStatus>,
) -> ThreadStatus {
    if open_run {
        ThreadStatus::Working
    } else if setup_failed || matches!(last_end, Some(RunStatus::Failed | RunStatus::Interrupted)) {
        ThreadStatus::Failed
    } else {
        ThreadStatus::Idle
    }
}

/// Why a thread's metadata cannot change.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TitleRejection {
    #[error("thread title must not be empty")]
    EmptyTitle,
    #[error("move the thread out of its worktree before changing its project")]
    InWorktree,
    #[error("only a project thread can move to a worktree")]
    NoProject,
    #[error("the thread moved concurrently")]
    Moved,
}

/// Validate an explicit title before recording it as user-owned.
///
/// # Errors
/// An explicitly supplied empty title is rejected.
pub(crate) fn validate_title(title: Option<&str>) -> Result<(), TitleRejection> {
    if title == Some("") {
        Err(TitleRejection::EmptyTitle)
    } else {
        Ok(())
    }
}

/// A thread's title, and whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Title {
    /// From the first prompt or the harness, which may replace it.
    Derived(String),
    User(String),
}

/// What the user can say about a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Metadata {
    pub(crate) title: Title,
    /// Where the thread is filed. Filing a thread does not move it: its
    /// directory changes only through a move (see [`super::placement`]).
    pub(crate) project: Option<String>,
}

impl Metadata {
    /// The title as shown.
    #[must_use]
    pub(crate) fn title(&self) -> &str {
        match &self.title {
            Title::Derived(title) | Title::User(title) => title,
        }
    }
}

/// Changes to [`Metadata`]. Clearing the title gives it back to the harness,
/// or else to the latest prompt.
#[derive(Debug, Default)]
pub(crate) struct Changes {
    pub(crate) title: Patch<String>,
    pub(crate) project: Patch<String>,
}

/// Where a cleared title comes from.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Derivable<'a> {
    /// The harness's latest title for the session.
    pub(crate) harness: Option<&'a str>,
    /// The latest prompt.
    pub(crate) prompt: Option<&'a str>,
}

/// Apply `changes` to a thread that may run in a linked worktree.
///
/// # Errors
/// Rejects an empty title, and filing a thread elsewhere than the project
/// whose worktree it runs in.
pub(crate) fn update(
    current: Metadata,
    in_worktree: bool,
    changes: Changes,
    derivable: Derivable<'_>,
) -> Result<Metadata, TitleRejection> {
    if in_worktree && !matches!(changes.project, Patch::Keep) {
        return Err(TitleRejection::InWorktree);
    }
    let title = match changes.title {
        Patch::Keep => current.title.clone(),
        Patch::Set(title) => {
            validate_title(Some(&title))?;
            Title::User(title)
        }
        Patch::Clear => Title::Derived(
            [derivable.harness, derivable.prompt]
                .into_iter()
                .flatten()
                .map(from_prompt)
                .find(|title| !title.is_empty())
                .unwrap_or_else(|| current.title().to_owned()),
        ),
    };
    Ok(Metadata {
        title,
        project: changes.project.apply(current.project),
    })
}

/// The handoff a move leaves for the next prompt. One still waiting for its
/// prompt stays as it is.
#[must_use]
pub(crate) fn handoff<T>(
    has_history: bool,
    prior: Option<T>,
    moved: impl FnOnce() -> T,
) -> Option<T> {
    prior.or_else(|| has_history.then(moved))
}

/// What a thread is doing, as far as triage cares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "triage reads working, failed, and awaiting-question as independent facts"
)]
pub(crate) struct Activity {
    /// A run is queued or running.
    pub(crate) working: bool,
    /// The latest run, or preparing the harness, failed.
    pub(crate) failed: bool,
    /// The agent awaits an answer from the user.
    pub(crate) awaiting_question: bool,
    /// Delegated tasks still under way.
    pub(crate) waiting_on: u32,
    /// The latest input or turn end, in Unix milliseconds.
    pub(crate) updated_at: i64,
    /// The user's latest input.
    pub(crate) last_input_at: Option<i64>,
}

/// Why a thread cannot be triaged as asked.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum TriageRejection {
    #[error("the thread is working; stop it first")]
    Working,
}

/// Apply an action by the user.
///
/// # Errors
/// See [`TriageRejection`].
pub(crate) fn triage(
    current: &Lifecycle,
    action: TriageAction,
    working: bool,
    now: i64,
) -> Result<Lifecycle, TriageRejection> {
    let mut next = current.clone();
    match action {
        TriageAction::Settle => {
            if working {
                return Err(TriageRejection::Working);
            }
            next.standing = Standing::Settled { at: now };
            next.unread = false;
        }
        TriageAction::Reopen => {
            next.standing = Standing::Open;
        }
        TriageAction::Archive => next.archived = true,
        TriageAction::Unarchive => next.archived = false,
        TriageAction::MarkUnread => next.unread = true,
        TriageAction::MarkRead => next.unread = false,
        TriageAction::Restore { lifecycle } => next = lifecycle,
    }
    Ok(next)
}

/// The user sent input.
#[must_use]
pub(crate) fn on_input(current: &Lifecycle) -> Lifecycle {
    Lifecycle {
        standing: Standing::Open,
        archived: false,
        ..current.clone()
    }
}

/// The agent started on something without the user.
#[must_use]
pub(crate) fn on_agent_activity(current: &Lifecycle) -> Lifecycle {
    Lifecycle {
        standing: Standing::Open,
        ..current.clone()
    }
}

/// The agent asked a question: the thread opens and is unread until someone
/// looks.
#[must_use]
pub(crate) fn on_request(current: &Lifecycle, watched: bool) -> Lifecycle {
    let mut next = on_agent_activity(current);
    next.unread |= !watched;
    next
}

/// A run ended.
#[must_use]
pub(crate) fn on_run_end(current: &Lifecycle, watched: bool) -> Lifecycle {
    let mut next = current.clone();
    next.unread |= !watched;
    next
}

/// The shelf a thread is on.
#[must_use]
pub(crate) const fn shelf(lifecycle: &Lifecycle, activity: &Activity) -> Shelf {
    if lifecycle.archived {
        return Shelf::Archived;
    }
    if matches!(lifecycle.standing, Standing::Settled { .. }) {
        return Shelf::Settled;
    }
    if activity.awaiting_question || activity.working || activity.waiting_on > 0 {
        return Shelf::Working;
    }
    Shelf::Active
}

/// What a thread wants from the user, most pressing first.
#[must_use]
pub(crate) const fn attention(lifecycle: &Lifecycle, activity: &Activity) -> Option<Attention> {
    if activity.awaiting_question {
        return Some(Attention::Question);
    }
    if !lifecycle.unread {
        return None;
    }
    if activity.failed && !activity.working {
        Some(Attention::Failure)
    } else {
        Some(Attention::Unread)
    }
}

/// Sorts a thread list from top to bottom: by shelf, and within each by when
/// it settled or its most recent use.
#[must_use]
pub(crate) fn sort_key(
    shelf: Shelf,
    lifecycle: &Lifecycle,
    activity: &Activity,
    thread: ThreadId,
) -> impl Ord + use<> {
    let rank = match shelf {
        Shelf::Settled => match lifecycle.standing {
            Standing::Settled { at } => -at,
            Standing::Open => 0,
        },
        Shelf::Working | Shelf::Active | Shelf::Archived => -activity.updated_at,
    };
    (shelf, rank, Reverse(thread))
}

const MAX: usize = 60;

/// Choose a readable title from the first usable line of a markdown prompt.
#[must_use]
pub(crate) fn from_prompt(text: &str) -> String {
    let mut fenced = false;
    let mut fallback = None;
    for raw in text.lines() {
        let raw = raw.trim();
        if raw.starts_with("```") || raw.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        let line = clean(raw);
        if line.is_empty() {
            continue;
        }
        if !fenced {
            return shorten(line);
        }
        if fallback.is_none() {
            fallback = Some(line);
        }
    }
    fallback.map_or_else(String::new, shorten)
}

fn clean(raw: &str) -> String {
    let mut line = raw;
    loop {
        if let Some(rest) = line.strip_prefix('>') {
            line = rest.trim_start();
            continue;
        }
        let Some((prefix, rest)) = line.split_once(char::is_whitespace) else {
            break;
        };
        let number = prefix
            .strip_suffix(['.', ')'])
            .filter(|number| !number.is_empty());
        if matches!(prefix, "-" | "*" | "+" | "[x]" | "[X]")
            || prefix.starts_with('#')
            || number.is_some_and(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
        {
            line = rest.trim_start();
        } else {
            break;
        }
    }
    let mut title = String::new();
    for word in line.split_whitespace() {
        let word = word.trim_matches('`').trim_matches('*');
        if word.is_empty() {
            continue;
        }
        if !title.is_empty() {
            title.push(' ');
        }
        title.push_str(word);
    }
    title.truncate(title.trim_end_matches([' ', ':', ';', ',']).len());
    title
}

fn shorten(line: String) -> String {
    let Some((end, _)) = line.char_indices().nth(MAX) else {
        return line;
    };
    let head = &line[..end];
    let sentence = head.char_indices().skip(20).find_map(|(i, ch)| {
        let after = i + ch.len_utf8();
        (matches!(ch, '.' | '?' | '!') && head[after..].starts_with(char::is_whitespace))
            .then(|| &head[..after])
    });
    if let Some(sentence) = sentence {
        return sentence.trim_end_matches('.').to_owned();
    }
    let head = &head[..head.char_indices().next_back().map_or(0, |(i, _)| i)];
    let cut = head
        .rsplit_once(' ')
        .and_then(|(words, _)| (words.chars().count() >= MAX / 2).then_some(words))
        .unwrap_or(head);
    let mut title = cut
        .trim_end_matches([' ', '.', ',', ':', ';', '-'])
        .to_owned();
    title.push('…');
    title
}

/// Keep explicit titles and discard blank titles reported by a harness.
#[must_use]
pub(crate) fn observed(current: String, user_title: bool, reported: Option<&str>) -> String {
    if user_title {
        return current;
    }
    reported
        .map(from_prompt)
        .filter(|title| !title.is_empty())
        .unwrap_or(current)
}

/// After a launch without a title, use the first usable queued input.
#[must_use]
pub(crate) fn enqueue(current: String, prompt: &str) -> String {
    if current.is_empty() {
        from_prompt(prompt)
    } else {
        current
    }
}

/// The size of a handoff. The newest turn is kept even when it alone is
/// larger, in part.
const HANDOFF_BYTES: usize = 24 * 1024;

/// Why a conversation continues in a new session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason<'a> {
    /// Its thread moved to another directory.
    Moved { from: &'a str, to: &'a str },
    /// Its harness could not reopen the session it was in.
    Reopened,
}

/// Build the handoff using transcript turns supplied newest first.
#[must_use]
pub(crate) fn note<'a>(
    reason: Reason<'_>,
    newest_first: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> String {
    let reason = match reason {
        Reason::Moved { from, to } => {
            format!(
                "The working directory moved from {from} to {to}. This conversation continues in a new session"
            )
        }
        Reason::Reopened => "The agent could not reopen its earlier session, so this conversation continues in a new one".to_owned(),
    };
    let mut turns = Vec::new();
    let mut size = 0;
    for (prompt, answer) in newest_first {
        let mut turn = format!("User: {prompt}\n\nAssistant: {answer}\n\n");
        if turns.is_empty() && turn.len() > HANDOFF_BYTES {
            turn.truncate(turn.floor_char_boundary(HANDOFF_BYTES));
            turn.push_str("…\n\n");
        }
        size += turn.len();
        if size > HANDOFF_BYTES && !turns.is_empty() {
            break;
        }
        turns.push(turn);
    }
    turns.reverse();
    format!(
        "<context>\n{reason}; its earlier turns, oldest first:\n\n{}</context>\n\n",
        turns.concat()
    )
}

/// The model and thinking labels come from the selected choices in the latest
/// snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Labels<'a> {
    pub(crate) model: Option<&'a str>,
    pub(crate) thinking: Option<&'a str>,
}

impl<'a> Labels<'a> {
    /// A selected value without a known choice retains its identifier as the
    /// label.
    #[must_use]
    pub(crate) fn from_options(options: &'a [ConfigOption]) -> Self {
        let label = |role| {
            options
                .iter()
                .find(|option| option.role() == role)
                .and_then(ConfigOption::selected_label)
        };
        Self {
            model: label(OptionRole::Model),
            thinking: label(OptionRole::Thinking),
        }
    }
}

/// Upper bound for one projected request body.
const REQUEST_BYTES: usize = limits::ENTRY_WIRE_BUDGET;
/// Room for pending requests in a thread-state notification, matching the
/// budget the unbounded implementation used.
const STATE_REQUESTS_BYTES: usize = 768 * limits::KIB;
/// Room for queued inputs in a thread-state notification.
const STATE_QUEUE_BYTES: usize = 64 * limits::KIB;
/// Applies the thread-state projection in place.
pub(in crate::workspace) fn project(state: &mut ThreadState) {
    let requests = std::mem::take(&mut state.requests);
    let (requests, requests_next) = request_page(requests, usize::MAX, STATE_REQUESTS_BYTES);
    state.requests = requests;
    state.requests_next = requests_next;

    let queue = std::mem::take(&mut state.queue);
    let (queue, queue_next) = queue_page(queue, usize::MAX, STATE_QUEUE_BYTES);
    state.queue = queue;
    state.queue_next = queue_next;
}

/// Projects one request body to [`REQUEST_BYTES`]. A form that does not fit
/// becomes a message preview; it is never a fabricated schema that could be
/// mistaken for one the harness supplied.
pub(in crate::workspace) fn request(mut request: RunRequest) -> RunRequest {
    if serialized_len(&request) <= REQUEST_BYTES {
        return request;
    }
    let RequestBodyView::Inline(RequestBody::Question { message, .. }) = &request.body else {
        // Requests are stored inline and projected once. A deferred body is
        // already bounded and never re-enters this projection.
        return request;
    };
    request.body = RequestBodyView::Deferred {
        message_preview: truncate_owned(message, limits::KIB),
    };
    debug_assert!(
        serialized_len(&request) <= REQUEST_BYTES,
        "request projection exceeded {REQUEST_BYTES} bytes"
    );
    request
}

/// Projects and caps one pending-request page. `requests` holds at most one
/// row beyond `limit`, so a full page can still expose its continuation
/// cursor without reading the rest of the queue.
pub(in crate::workspace) fn request_page(
    requests: Vec<RunRequest>,
    limit: usize,
    budget: usize,
) -> (Vec<RunRequest>, Option<HarnessRequestId>) {
    let mut page: Vec<RunRequest> = Vec::new();
    let mut used = 0;
    for request in requests {
        let request = self::request(request);
        let bytes = serialized_len(&request) + 1;
        if page.len() >= limit || (!page.is_empty() && used + bytes > budget) {
            let next = page.last().map(|request| request.id);
            return (page, next);
        }
        used += bytes;
        page.push(request);
    }
    (page, None)
}

/// Projects and caps one queued-input page, using the same lookahead rule as
/// [`request_page`].
pub(in crate::workspace) fn queue_page(
    inputs: Vec<QueuedInputSummary>,
    limit: usize,
    budget: usize,
) -> (Vec<QueuedInputSummary>, Option<RunId>) {
    let mut page: Vec<QueuedInputSummary> = Vec::new();
    let mut used = 0;
    for input in inputs {
        let bytes = serialized_len(&input) + 1;
        if page.len() >= limit || (!page.is_empty() && used + bytes > budget) {
            let next = page.last().map(|input| input.run);
            return (page, next);
        }
        used += bytes;
        page.push(input);
    }
    (page, None)
}

#[cfg(test)]
mod tests {
    use viz_protocol::{HarnessRequestId, Prompt, QueuedInput, RunId, ThreadId, ThreadStatus};

    use super::*;

    const THREAD: ThreadId = ThreadId::from_u128(1);

    fn request(id: u128, schema_bytes: usize) -> RunRequest {
        RunRequest {
            id: HarnessRequestId::from_u128(id),
            thread: THREAD,
            run: RunId::from_u128(id),
            created_at: 0,
            body: RequestBodyView::Inline(RequestBody::Question {
                message: "answer".into(),
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {"answer": {"type": "string", "description": "x".repeat(schema_bytes)}},
                }),
            }),
            state: viz_protocol::RequestState::Pending,
        }
    }

    fn state(requests: Vec<RunRequest>, queue: Vec<QueuedInputSummary>) -> ThreadState {
        ThreadState {
            status: ThreadStatus::Working,
            harness: "echo".into(),
            project: None,
            worktree: None,
            cwd: "/tmp".into(),
            options: Vec::new(),
            commands: Vec::new(),
            attachments: AttachmentCapabilities::default(),
            live: None,
            usage: None,
            requests,
            requests_next: None,
            queue,
            queue_next: None,
            held: false,
            setup_failure: None,
            capacity: None,
        }
    }

    #[test]
    fn a_large_pending_form_is_deferred_without_fabricating_a_schema() {
        let original = request(1, 300 * limits::KIB);
        let mut state = state(vec![original.clone()], Vec::new());
        project(&mut state);

        assert_eq!(state.requests.len(), 1);
        let RequestBodyView::Deferred { message_preview } = &state.requests[0].body else {
            panic!("the oversized form was not deferred");
        };
        assert_eq!(message_preview, "answer");
        assert!(serialized_len(&state.requests[0]) <= REQUEST_BYTES);
        assert_eq!(state.requests_next, None);

        let full = request(1, 300 * limits::KIB);
        let RequestBodyView::Inline(RequestBody::Question { schema, .. }) = &full.body else {
            panic!("the stored request lost its full body");
        };
        assert!(serialized_len(&full) > REQUEST_BYTES);
        assert!(schema["properties"]["answer"]["description"].is_string());
        let deferred = serde_json::to_value(&state.requests[0].body).expect("serialize body");
        assert_eq!(deferred["state"], "deferred");
        assert!(deferred.get("schema").is_none());
        assert_eq!(original, full);
    }

    #[test]
    fn requests_beyond_the_state_page_are_reachable_by_cursor() {
        let requests: Vec<_> = (1..=40).map(|id| request(id, 40 * limits::KIB)).collect();
        let mut state = state(requests.clone(), Vec::new());
        project(&mut state);

        assert_ne!(state.requests, Vec::new());
        assert!(state.requests_next.is_some());
        assert!(state.requests.len() < requests.len());

        let mut seen: Vec<_> = state.requests.iter().map(|request| request.id).collect();
        let mut after = state.requests_next;
        while let Some(cursor) = after {
            let rows: Vec<_> = requests
                .iter()
                .filter(|request| request.id > cursor)
                .take(4)
                .cloned()
                .collect();
            let (page, next) = request_page(rows, 3, limits::PAGE_WIRE_BYTES);
            assert_ne!(page, Vec::new());
            seen.extend(page.iter().map(|request| request.id));
            after = next;
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), requests.len());
    }

    #[test]
    fn every_queued_input_beyond_the_state_budget_is_reachable() {
        let queue: Vec<_> = (1..=600)
            .map(|id| {
                QueuedInputSummary::from(QueuedInput {
                    run: RunId::from_u128(id),
                    prompt: Prompt::new("x".repeat(512)),
                })
            })
            .collect();
        let mut state = state(Vec::new(), queue.clone());
        project(&mut state);

        assert_ne!(state.queue, Vec::new());
        assert!(state.queue_next.is_some());
        assert!(state.queue.len() < queue.len());

        let mut seen: Vec<_> = state.queue.iter().map(|input| input.run).collect();
        let mut after = state.queue_next;
        while let Some(cursor) = after {
            let rows: Vec<_> = queue
                .iter()
                .filter(|input| input.run > cursor)
                .take(51)
                .cloned()
                .collect();
            let (page, next) = queue_page(rows, 50, limits::PAGE_WIRE_BYTES);
            assert_ne!(page, Vec::new());
            seen.extend(page.iter().map(|input| input.run));
            after = next;
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), queue.len());
    }
}

impl Workspace {
    pub(crate) async fn triage(self: &Arc<Self>, request: TriageThread) -> Result<Triaged, Error> {
        let TriageThread { thread, action } = request;
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                let (prior, activity) = lifecycle(tx, thread).await?;
                let lifecycle = triage(&prior, action, activity.working, now())?;
                save_lifecycle(tx, thread, &lifecycle).await?;
                let housekeeping = if lifecycle.archived == prior.archived {
                    None
                } else {
                    let binding = StoredThread::require(tx, thread).await?.into_binding();
                    let command = if lifecycle.archived {
                        Housekeeping::Archive
                    } else {
                        Housekeeping::Unarchive
                    };
                    Some(ThreadMsg::Housekeep(Box::new(binding), command))
                };
                tx.after(move || {
                    ws.relist(thread);
                    if let Some(message) = housekeeping {
                        ws.post(thread, message);
                    }
                });
                Ok(Triaged { prior, lifecycle })
            })
            .await
    }
}

/// A directory awaiting a thread row. Dropped attempts expire through GC.
pub(super) struct PreparedScratch(String);

impl PreparedScratch {
    pub(super) async fn adopt(self, db: &mut SqliteConnection) -> Result<String, Error> {
        let removed = sqlx::query("DELETE FROM scratch_stages WHERE path = ?1")
            .bind(&self.0)
            .execute(db)
            .await?
            .rows_affected();
        if removed == 0 {
            return Err(Error::unavailable("scratch stage expired"));
        }
        Ok(self.0)
    }
}

/// Creates the scratch root in the state directory, which must lie outside
/// Git so a scratch thread never runs inside someone's repository.
pub(super) async fn root(state: &Path, cancel: &CancellationToken) -> Result<PathBuf, OpenError> {
    match viz_git::Repository::discover(state, cancel).await {
        Err(viz_git::Error::NotRepository) => {}
        Ok(_) => return Err(OpenError::StateInGit(state.to_owned())),
        Err(source) => {
            return Err(OpenError::Git {
                path: state.to_owned(),
                source,
            });
        }
    }
    let root = state.join("scratch");
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|source| OpenError::CreateDirectory {
            path: root.clone(),
            source,
        })?;
    canonical(&root).await
}

impl Workspace {
    /// Provisions a private directory for a new projectless thread.
    pub(super) async fn prepare_scratch(&self, title: &str) -> Result<PreparedScratch, Error> {
        let Ok(created_at) = jiff::Timestamp::from_millisecond(now()) else {
            return Err(Error::invalid("invalid scratch creation time"));
        };
        let date = created_at
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date()
            .to_string();
        let suffix = Uuid::new_v4().simple().to_string();
        let path = self.scratch.join(scratch_name(&date, title, &suffix[..8]));
        let cwd = projects::path_text(&path)?.to_owned();
        let cwd = self
            .db
            .write(async move |tx| {
                let now = now();
                let __sqlx_arg28_0 = cwd.clone();
                let __sqlx_arg28_1 = now;
                sqlx::query!(
                    "INSERT INTO scratch_stages (path, created_at) VALUES (?1, ?2)",
                    __sqlx_arg28_0,
                    __sqlx_arg28_1,
                )
                .execute(&mut **tx)
                .await?;
                Ok(cwd)
            })
            .await?;
        tokio::fs::create_dir(path).await?;
        Ok(PreparedScratch(cwd))
    }
}

/// The branch prefix of generated names.
const BRANCH_PREFIX: &str = "viz/";
/// The longest generated branch or directory slug.
const SLUG_MAX: usize = 40;

/// A working directory, and the linked worktree containing it, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checkout {
    pub(crate) cwd: String,
    pub(crate) worktree: Option<String>,
}

/// Why a thread cannot be placed, or a checkout removed.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PlacementRejection {
    #[error("a worktree requires a project")]
    NoProject,
    #[error("{0} is not a worktree viz created")]
    Unmanaged(String),
    #[error("thread {user} still runs in {path}")]
    InUse { user: ThreadId, path: String },
}

/// A directory and the repository it is in, if any.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Site<'a> {
    pub(crate) path: &'a str,
    pub(crate) repository: Option<&'a Path>,
}

/// Whether `site` is a place in `project`: in its repository, or below its
/// directory if it has none.
#[must_use]
pub(crate) fn within(site: Site<'_>, project: Site<'_>) -> bool {
    match (site.repository, project.repository) {
        (Some(site), Some(project)) => site == project,
        (None | Some(_), None) => Path::new(site.path).starts_with(project.path),
        (None, Some(_)) => false,
    }
}

/// A thread on disk: the project it is filed under, and where it runs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placed<'a> {
    pub(crate) project: Option<&'a str>,
    pub(crate) checkout: &'a Checkout,
    /// The checkout is a place in the project (see [`within`]).
    pub(crate) within: bool,
}

impl<'a> Placed<'a> {
    /// The directory a worktree for `project` branches from and mirrors: this
    /// thread's own when it is a place in that project, or else the project's.
    #[must_use]
    pub(crate) fn source(self, project: &'a str) -> &'a str {
        if self.within && self.project == Some(project) {
            &self.checkout.cwd
        } else {
            project
        }
    }
}

/// The project a child is filed under: the one it names, or its local
/// parent's.
#[must_use]
pub(crate) fn child_project<'a>(
    target: Option<&'a str>,
    parent: Option<Placed<'a>>,
) -> Option<&'a str> {
    target.or_else(|| parent?.project)
}

/// Where a child without a worktree of its own runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlacementChoice<'a> {
    /// In the parent's checkout.
    Parent(&'a Checkout),
    /// In the project's checkout.
    Project(&'a str),
    /// In the server's default directory.
    Default,
}

/// Place a child.
///
/// A child that names its project runs in that project's checkout. One that
/// names none shares its local parent's, unless that lies outside the project
/// the two are filed under.
#[must_use]
pub(crate) const fn child<'a>(
    target: Option<&'a str>,
    parent: Option<Placed<'a>>,
) -> PlacementChoice<'a> {
    match (target, parent) {
        (Some(project), _) => PlacementChoice::Project(project),
        (None, None) => PlacementChoice::Default,
        (None, Some(parent)) => match parent.project {
            Some(project) if !parent.within => PlacementChoice::Project(project),
            Some(_) | None => PlacementChoice::Parent(parent.checkout),
        },
    }
}

/// The project a child's own worktree belongs to, and where it branches from.
///
/// # Errors
/// A worktree belongs to a project.
pub(crate) fn child_worktree<'a>(
    target: Option<&'a str>,
    parent: Option<Placed<'a>>,
) -> Result<(&'a str, &'a str), PlacementRejection> {
    let project = child_project(target, parent).ok_or(PlacementRejection::NoProject)?;
    let source = parent.map_or(project, |parent| parent.source(project));
    Ok((project, source))
}

/// Rejects removal of a managed checkout while another thread uses it.
pub(crate) fn removable(path: &str, user: Option<ThreadId>) -> Result<(), PlacementRejection> {
    user.map_or(Ok(()), |user| {
        Err(PlacementRejection::InUse {
            user,
            path: path.to_owned(),
        })
    })
}

/// The stem of a generated branch for a thread.
#[must_use]
pub(crate) fn branch_stem(title: &str) -> String {
    format!("{BRANCH_PREFIX}{}", slug(title, "thread"))
}

/// Pick a collision-free generated branch name from the local ref names.
#[must_use]
pub(crate) fn available_branch<'a>(
    title: &str,
    requested: Option<&str>,
    prefix: Option<&str>,
    names: impl IntoIterator<Item = &'a str>,
) -> String {
    if let Some(requested) = requested {
        return requested.to_owned();
    }
    let names = names.into_iter().collect::<std::collections::HashSet<_>>();
    let stem = prefix.map_or_else(
        || branch_stem(title),
        |prefix| format!("{prefix}{}", slug(title, "thread")),
    );
    let last = u32::try_from(names.len())
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    (1..=last)
        .map(|suffix| numbered(&stem, suffix))
        .find(|candidate| !names.contains(candidate.as_str()))
        .unwrap_or(stem)
}

/// The repository's directory under the managed worktrees root.
#[must_use]
pub(crate) fn repository_dir(name: &str) -> String {
    slug(name, "repo")
}

/// The stem of a managed checkout directory for a branch.
#[must_use]
pub(crate) fn worktree_stem(branch: &str) -> String {
    slug(branch, "worktree")
}

/// Number colliding names while keeping the first candidate unsuffixed.
#[must_use]
pub(crate) fn numbered(stem: &str, suffix: u32) -> String {
    if suffix == 1 {
        stem.to_owned()
    } else {
        format!("{stem}-{suffix}")
    }
}

fn slug(text: &str, fallback: &str) -> String {
    let mut slug = String::new();
    for word in text
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if slug.len() + word.len() + usize::from(!slug.is_empty()) > SLUG_MAX {
            break;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(&word.to_ascii_lowercase());
    }
    if slug.is_empty() {
        fallback.to_owned()
    } else {
        slug
    }
}

/// Name a fresh projectless workspace from its creation date, title, and unique
/// suffix.
#[must_use]
pub(crate) fn scratch_name(date: &str, title: &str, suffix: &str) -> String {
    format!("{date}-{}-{suffix}", slug(title, "thread"))
}
