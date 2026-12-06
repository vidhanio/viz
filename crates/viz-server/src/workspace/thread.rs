//! Thread lifetime and thread-scoped transactions. Harness and Git effects
//! run on either side of the commit as required by their ownership.

use std::{path::Path, sync::Arc};

use rusqlite::{Connection, OptionalExtension as _, params};
use viz_protocol::{
    CancelDelivery, CancelledDelivery, LaunchThread, Launched, Patch, Prompt, RunId, SendInput,
    Sent, StopScope, StopThread, Stopped, ThreadId, ThreadUpdated, UpdateThread, Withdrawal,
};

use super::{
    Workspace, attachments, delegations,
    runs::{self, NewRun, Origin},
    scratch,
    store::{self, NewThread, SavedSession, StoredThread},
    worker::Intent,
    worktree::{self, Placement},
};
use crate::{
    acp::{Housekeeping, Selection},
    error::Error,
    rpc::{CallCtx, Principal},
    workspace::decisions::{placement, runs as decisions, threads, titles},
};

/// The thread an earlier launch with `request_id` created.
fn launched(db: &Connection, request_id: Option<&str>) -> Result<Option<Launched>, Error> {
    let Some(request_id) = request_id else {
        return Ok(None);
    };
    Ok(db
        .prepare_cached("SELECT thread, run FROM launch_requests WHERE request_id = ?1")?
        .query_row([request_id], |row| {
            Ok(Launched {
                thread: row.get(0)?,
                run: row.get(1)?,
            })
        })
        .optional()?)
}

/// The receipt a keyed stop committed, with its exact input.
fn stop_receipt(
    db: &Connection,
    principal: &Principal,
    request_id: &str,
) -> Result<Option<(ThreadId, StopScope, Stopped)>, Error> {
    let stored = db
        .prepare_cached(
            "SELECT thread, scope, response FROM stop_receipts
             WHERE principal = ?1 AND request_id = ?2",
        )?
        .query_row(params![principal.key(), request_id], |row| {
            Ok((
                row.get::<_, ThreadId>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .optional()?;
    stored
        .map(|(thread, scope, response)| {
            Ok((
                thread,
                store::from_json(&scope)?,
                store::from_json(&response)?,
            ))
        })
        .transpose()
}

/// Checked inside the writer transaction so a delayed request cannot commit
/// after the owner acknowledges the cancellation fence.
fn require_delivery_open(
    db: &Connection,
    principal: &Principal,
    child: ThreadId,
    key: &str,
) -> Result<(), Error> {
    let cancelled: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM cancelled_deliveries
         WHERE principal = ?1 AND child = ?2 AND request_id = ?3)",
        params![principal.key(), child, key],
        |row| row.get(0),
    )?;
    if cancelled {
        return Err(Error::invalid("delegated delivery was cancelled"));
    }
    Ok(())
}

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
        let parent = match args.parent {
            Some(parent) if ctx.delegator().is_none() => {
                let binding = self
                    .db
                    .read(move |db| Ok(StoredThread::require(db, parent)?.into_binding()))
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
                        .launch_in(ctx, args, None, Some(&shared))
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
                .launch_in(ctx, args, default_model, None)
                .await
                .map(|(launched, _)| launched);
        }
        let target = args.placement.worktree.clone();
        let named = args.placement.project.clone();
        let (project, source) = placement::child_worktree(named.as_deref(), placed)?;
        let (project, source) = (project.to_owned(), source.to_owned());
        args.placement.project = Some(project.clone());
        let request_id = args.request_id.clone();
        let known = project.clone();
        if let Some(found) = self
            .db
            .read(move |db| {
                if let Some(found) = launched(
                    db,
                    request_id
                        .as_ref()
                        .map(viz_protocol::IdempotencyKey::as_str),
                )? {
                    return Ok(Some(found));
                }
                store::StoredProject::require(db, &known)?;
                Ok(None)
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
                    .place(&project, Path::new(&source), target.as_ref(), &title)
                    .await?;
                let result = workspace
                    .launch_in(ctx, args, default_model, Some(&placement))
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
    /// [`launch_defaults`](crate::workspace::decisions::projects::launch_defaults).
    async fn project_defaults(&self, args: &mut LaunchThread) -> Result<Option<String>, Error> {
        let Some(project) = args.placement.project.clone() else {
            return Ok(None);
        };
        let preferences = self
            .db
            .read(move |db| Ok(store::StoredProject::require(db, &project)?.settings))
            .await?;
        Ok(crate::workspace::decisions::projects::launch_defaults(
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
        self.launch_tx(ctx, args, default_model, placement, scratch)
            .await
    }

    async fn launch_tx(
        self: &Arc<Self>,
        ctx: CallCtx,
        args: LaunchThread,
        default_model: Option<String>,
        placement: Option<&Placement>,
        scratch: Option<scratch::PreparedScratch>,
    ) -> Result<(Launched, bool), Error> {
        let placement_checkout = placement.map(|p| p.checkout.clone());
        let scratch_cwd = scratch.as_ref().map(|s| s.cwd.clone());
        let ws = Arc::clone(self);
        let result = self
            .db
            .write(move |tx| {
                let request = args
                    .request_id
                    .as_ref()
                    .map(viz_protocol::IdempotencyKey::as_str);
                if let (Some(child), Some(key)) = (args.child, request) {
                    require_delivery_open(tx, &ctx.principal, child, key)?;
                }
                if let Some(found) = launched(tx, request)? {
                    return Ok((found, false));
                }
                threads::validate_title(args.title.as_deref())?;
                let (harness, _) = ws.harness(args.placement.harness.as_deref())?;
                let checkout = match (placement_checkout, scratch_cwd) {
                    (Some(checkout), _) => checkout,
                    (None, Some(cwd)) => placement::Checkout {
                        cwd,
                        worktree: None,
                    },
                    (None, None) => {
                        let cwd = if let Some(project) = args.placement.project.as_deref() {
                            store::StoredProject::require(tx, project)?;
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
                // A peer delegating names its thread; a parent here must exist.
                let parent_environment = ctx.delegator().map(str::to_owned);
                if let Some(parent) = args.parent
                    && parent_environment.is_none()
                {
                    store::require_thread(tx, parent)?;
                }
                let session = SavedSession {
                    desired: args.options,
                    selection: selection(args.placement.model, args.placement.thinking),
                    default_model,
                    ..SavedSession::default()
                };
                let thread = store::create_thread_record(
                    &ws.reservations,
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
                )?;
                let run = if let Some(prompt) = &args.prompt {
                    if let Some(parent) = args.parent
                        && parent_environment.is_none()
                    {
                        let ids: Vec<String> = prompt.attachments().map(|item| item.id).collect();
                        attachments::share_attachments(tx, parent, thread, &ids)?;
                    }
                    attachments::claim_prompt(
                        tx,
                        &ws.leases,
                        &ctx.principal.key(),
                        thread,
                        prompt,
                    )?;
                    Some(runs::enqueue(tx, thread, NewRun::new(prompt))?)
                } else {
                    None
                };
                if let Some(request_id) = request {
                    tx.execute(
                        "INSERT INTO launch_requests (request_id, thread, run) VALUES (?1, ?2, ?3)",
                        params![request_id, thread, run],
                    )?;
                }
                let launched = Launched { thread, run };
                tx.after(move || {
                    ws.relist(thread);
                    ws.kick(thread, run.is_none());
                });
                Ok((launched, true))
            })
            .await;
        scratch::discard_unused(scratch, matches!(result, Ok((_, true)))).await;
        result
    }

    /// Queues an input, steering a running turn. Without a prompt, asks the
    /// agent to continue where it stopped.
    pub(crate) async fn send(
        self: &Arc<Self>,
        principal: Principal,
        args: SendInput,
    ) -> Result<Sent, Error> {
        let thread = args.thread;
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                store::require_thread(tx, thread)?;
                let request = args
                    .request_id
                    .as_ref()
                    .map(viz_protocol::IdempotencyKey::as_str);
                if let Some(key) = request {
                    require_delivery_open(tx, &principal, thread, key)?;
                }
                let previous = request
                    .map(|request| runs::by_request(tx, thread, request))
                    .transpose()?
                    .flatten();
                let active = match previous {
                    Some(_) => None,
                    None => runs::active_run_from(tx, thread)?,
                };
                let steer = match decisions::submit(decisions::SubmissionState { previous, active })
                {
                    decisions::Submission::Replay(run) => return Ok(Sent { run }),
                    decisions::Submission::Enqueue { steer } => steer,
                };
                if let Some(prompt) = &args.prompt {
                    attachments::claim_prompt(tx, &ws.leases, &principal.key(), thread, prompt)?;
                }
                let held = runs::take_held(tx, thread)?;
                let (prompt, origin) = merge_held(&held, args.prompt);
                let prompt = &prompt;
                let run = runs::enqueue(
                    tx,
                    thread,
                    NewRun {
                        origin,
                        request_id: request,
                        ..NewRun::new(prompt)
                    },
                )?;
                if let Some(active) = steer {
                    store::withdraw_pending(tx, Some(active), Withdrawal::Steered)?;
                }
                tx.after(move || {
                    if let Some(active) = steer {
                        ws.steer_active(thread, active);
                    }
                    ws.relist(thread);
                    ws.kick(thread, false);
                });
                Ok(Sent { run })
            })
            .await
    }

    /// Call after committing the withdrawal of the run's pending requests.
    pub(super) fn steer_active(&self, thread: ThreadId, active: RunId) {
        self.requests.release_run(active);
        if let Some(driver) = self.workers.get(thread) {
            driver.signal(active, Intent::Steer);
        }
    }

    /// Fences a delivery before reporting it absent, or stops the child if
    /// the delivery reached its owner. A lost cancellation reply is retryable.
    pub(crate) async fn cancel_delivery(
        self: &Arc<Self>,
        ctx: CallCtx,
        input: CancelDelivery,
    ) -> Result<CancelledDelivery, Error> {
        let principal = ctx.principal.clone();
        let principal_key = principal.key();
        let delegator = ctx.delegator().map(str::to_owned);
        let launched = self
            .db
            .write(move |tx| {
                let key = input.request_id.as_str();
                let mut committed = launched(tx, Some(key))?;
                if committed.is_none() {
                    committed = runs::by_request(tx, input.thread, key)?.map(|run| Launched {
                        thread: input.thread,
                        run: Some(run),
                    });
                }
                if let Some(found) = committed {
                    let binding = StoredThread::require(tx, found.thread)?.into_binding();
                    if binding.parent != Some(input.parent)
                        || binding.parent_environment.as_deref() != delegator.as_deref()
                    {
                        return Err(Error::invalid("delivery does not belong to this parent"));
                    }
                }
                tx.execute(
                    "INSERT OR IGNORE INTO cancelled_deliveries (principal, child, request_id)
                 VALUES (?1, ?2, ?3)",
                    params![principal_key, input.thread, key],
                )?;
                Ok(committed)
            })
            .await?;
        if let Some(child) = launched {
            match self
                .stop(
                    ctx.principal.clone(),
                    StopThread {
                        thread: child.thread,
                        scope: StopScope::All,
                        request_id: None,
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
        principal: Principal,
        args: StopThread,
    ) -> Result<Stopped, Error> {
        let StopThread {
            thread,
            scope,
            request_id,
        } = args;
        let request_id = request_id.map(|key| key.as_str().to_owned());
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                if let Some(key) = request_id.as_deref()
                    && let Some((stored_thread, stored_scope, receipt)) =
                        stop_receipt(tx, &principal, key)?
                {
                    if stored_thread != thread || stored_scope != scope {
                        return Err(Error::invalid(
                            "requestId was already used for a different stop",
                        ));
                    }
                    return Ok(receipt);
                }
                store::require_thread(tx, thread)?;
                if let StopScope::Run { run } = scope
                    && runs::read_run(tx, thread, Some(run))?.is_none()
                {
                    return Err(Error::NoRun { thread, run });
                }
                let waiting = super::admission::waiting_group(tx, thread)?;
                let cancellation = runs::cancel(tx, thread, scope)?;
                if let Some(group) = waiting {
                    ws.wake_quota(tx, &group)?;
                }
                let active = cancellation.active;
                if let Some(active) = active {
                    store::withdraw_pending(tx, Some(active), Withdrawal::Cancelled)?;
                }
                // A turn stop addresses the attempt that was running, not a
                // later queued run. Only when nothing was running does the
                // response fall back to the thread's latest run.
                let addressed = match scope {
                    StopScope::Run { run } => Some(run),
                    StopScope::Turn | StopScope::All => active,
                };
                let addressed = match addressed {
                    Some(run) => runs::read_run(tx, thread, Some(run))?,
                    None => runs::read_run(tx, thread, None)?,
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
                if let Some(key) = request_id.as_deref() {
                    tx.execute(
                        "INSERT INTO stop_receipts (principal, request_id, thread, scope, response)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            principal.key(),
                            key,
                            thread,
                            store::json(&scope)?,
                            store::json(&stopped)?
                        ],
                    )?;
                }
                let delegations =
                    scope == StopScope::All && delegations::stop_delegations_of(tx, thread)?;
                tx.after(move || {
                    if let Some(active) = active {
                        ws.requests.release_run(active);
                        if let Some(driver) = ws.workers.get(thread) {
                            driver.signal(active, Intent::Stop);
                        }
                    }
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
            .write(move |tx| {
                store::require_thread(tx, thread)?;
                tx.after(move || ws.kick(thread, true));
                Ok(())
            })
            .await
    }

    /// Starts a held queue now instead of waiting for the next input.
    pub(crate) async fn release_queue(self: &Arc<Self>, thread: ThreadId) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                runs::release(tx, thread)?;
                tx.after(move || {
                    ws.relist(thread);
                    ws.kick(thread, false);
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
            .write(move |tx| {
                let record = StoredThread::require(tx, thread)?;
                let in_worktree = record.worktree.is_some();
                let current = record.metadata();
                if let Patch::Set(project) = &changes.project {
                    store::StoredProject::require(tx, project)?;
                }
                let harness = record.saved_session().title;
                let prompt = match changes.title {
                    Patch::Clear => runs::replay_prompts(tx, thread, false)?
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
                store::save_metadata(tx, thread, &updated)?;
                tx.after(move || ws.relist(thread));
                Ok((current, updated))
            })
            .await?;
        if let threads::Title::User(title) = &updated.title
            && updated.title != current.title
            && let Some(driver) = self.workers.get(thread)
        {
            driver.title(title.clone());
        }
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
                .read(move |db| {
                    StoredThread::require(db, thread)?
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
            let (reservation, idle_driver) = self
                .db
                .write(move |tx| {
                    let binding = StoredThread::require(tx, thread)?.into_binding();
                    if binding.checkout.worktree.as_deref() != Some(owned.as_str()) {
                        return Err(threads::Rejection::Moved.into());
                    }
                    runs::require_idle(tx, thread)?;
                    Self::require_unused(tx, &owned, Some(thread))?;
                    let reservation = ws.reserve(Path::new(&owned))?;
                    Ok((reservation, ws.workers.remove(thread)))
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
        let ws = Arc::clone(self);
        let binding = self
            .db
            .write(move |tx| {
                let binding = StoredThread::require(tx, thread)?.into_binding();
                if let Some((path, token)) = release {
                    if binding.checkout.worktree.as_deref() != Some(path.as_str()) {
                        return Err(threads::Rejection::Moved.into());
                    }
                    runs::require_idle(tx, thread)?;
                    Self::require_unused(tx, &path, Some(thread))?;
                    tx.execute(
                        "INSERT INTO worktree_releases (path, token) VALUES (?1, ?2)
                         ON CONFLICT (path) DO UPDATE SET token = excluded.token",
                        params![path, token],
                    )?;
                }
                delegations::release_delegations_of(tx, thread)?;
                let waiting = super::admission::waiting_group(tx, thread)?;
                let waiters = match runs::active_run_from(tx, thread)? {
                    Some(run) => super::admission::released(tx, run)?,
                    None => Vec::new(),
                };
                tx.execute("DELETE FROM threads WHERE id = ?1", [thread])?;
                if let Some(group) = waiting {
                    ws.wake_quota(tx, &group)?;
                }
                tx.after(move || {
                    for waiter in waiters {
                        ws.workers.wake(waiter);
                    }
                    ws.updates.remove(thread);
                    ws.settled(thread);
                    ws.delegations.notify_one();
                });
                Ok(binding)
            })
            .await?;
        if let Some(driver) = self.workers.remove(thread) {
            driver.close().await;
        }
        self.housekeep(&binding, Housekeeping::Delete);
        if let Err(error) = tokio::fs::remove_dir_all(self.attachment_dir(thread)).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%thread, error = &error as &dyn std::error::Error, "removing materialized thread attachments");
        }
        if let Some((path, _, _reservation)) = reserved {
            self.remove_released_worktree(&path).await?;
            self.journal.invalidate(&path);
        }
        Ok(())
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
