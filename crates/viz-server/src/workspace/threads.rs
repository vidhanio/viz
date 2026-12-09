//! Thread lifetime, persisted records, triage, and state projection.
//!
//! A thread is the durable unit around one harness conversation. Its row owns
//! the project, checkout, lifecycle, session, and metadata; runs, requests,
//! transcripts, and attachments name it. Harness and Git effects run on either
//! side of the commit as required by their ownership.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use sqlx::SqliteConnection;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use viz_protocol::{
    CancelDelivery, ConfigOption, DeliveryCancelled, ForkThread, HarnessRequestId, LaunchThread,
    Launched, Lifecycle, OptionChange, OptionRole, OptionValue, Patch, Prompt, RequestBodyView,
    RunId, RunRequest, RunStatus, SendInput, Sent, Standing, StopScope, StopThread, Stopped,
    SubagentInfo, ThreadDeleted, ThreadId, ThreadState, ThreadStatus, ThreadSummary, ThreadUpdated,
    ThreadWorktree, TriageAction, TriageThread, Triaged, UpdateThread, Withdrawal, limits,
};

use super::{
    OpenError, Workspace, blobs, canonical, delegations,
    deliveries::{self, Cancellation, Delivery, Operation, RequestKey},
    drafts,
    git::{self, Placement},
    now, projects, requests,
    reservations::Reservation,
    runs::{self, NewRun, Origin},
    session_store::{self, SessionColumns},
    supervisor::{ThreadMsg, supervisor_closed},
    transcript::{self, serialized_len, truncate_owned},
};
use crate::{
    acp::{self, Desired, Housekeeping, Selection},
    error::Error,
    rpc::CallCtx,
    wire::{AttachmentCapabilities, Command, SetupFailure, Usage},
    workspace::StoredId,
};

fn selection(model: Option<String>, thinking: Option<String>) -> Option<Selection> {
    (model.is_some() || thinking.is_some()).then_some(Selection { model, thinking })
}

impl Workspace {
    /// Forks an existing thread into a new thread with a copy of its
    /// conversation history. Attempts native ACP `session/fork` when advertised
    /// and the source thread holds a saved session ID, falling back cleanly to
    /// a fresh session with handoff context when unsupported.
    pub(crate) async fn fork_thread(self: &Arc<Self>, args: ForkThread) -> Result<Launched, Error> {
        validate_title(args.title.as_deref())?;
        let source_id = args.thread;
        let (source, has_history) = self
            .db
            .read(async move |db| {
                let source = StoredThread::require(db, source_id).await?;
                let has_history = runs::has_history(db, source_id).await?;
                Ok((source, has_history))
            })
            .await?;
        let new_thread = ThreadId::new();
        let session = self
            .prepare_forked_session(&source, new_thread, has_history)
            .await?;
        self.commit_forked_thread(source, new_thread, args.title, session)
            .await
    }

    async fn prepare_forked_session(
        &self,
        source: &StoredThread,
        new_thread: ThreadId,
        has_history: bool,
    ) -> Result<SavedSession, Error> {
        let forked = if source.session.can_fork
            && let Some(source_session_id) = source.session.session_id.as_deref()
        {
            let (_, config) = self.harness(Some(&source.harness))?;
            let mut setup = viz_acp::SessionSetup::new(&source.cwd);
            setup.instructions = Some(self.agent.instructions(new_thread));
            setup.additional_directories = source
                .additional_directories
                .iter()
                .map(PathBuf::from)
                .collect();
            let env = self.agent.env();
            acp::fork_session(
                &self.harness_processes,
                config,
                source_session_id,
                setup,
                &env,
            )
            .await?
        } else {
            None
        };
        let mut session = SavedSession {
            options: source.session.options.clone(),
            commands: source.session.commands.clone(),
            desired: source.session.desired.clone(),
            attachments: source.session.attachments,
            can_fork: source.session.can_fork,
            selection: source.session.selection.clone(),
            ..SavedSession::default()
        };
        if let Some(forked) = forked {
            session.session_id = Some(forked.session_id);
            if !forked.options.is_empty() {
                session.options = forked.options;
            }
            session.attachments = forked.attachments;
            session.can_fork = forked.can_fork;
        } else if has_history {
            session.handoff = Some(Handoff::Reopened);
        }
        Ok(session)
    }

    async fn commit_forked_thread(
        self: &Arc<Self>,
        source: StoredThread,
        new_thread: ThreadId,
        explicit_title: Option<String>,
        session: SavedSession,
    ) -> Result<Launched, Error> {
        let source_id = source.id;
        let session_id_for_clone = session.session_id.clone();
        let (title, user_title) = match explicit_title {
            Some(title) => (title, true),
            None => (source.title, false),
        };
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                require_thread(tx, source_id).await?;
                let id_key = new_thread.stored();
                let now_value = now();
                let parent_key = source.parent.map(StoredId::stored);
                sqlx::query!(
                    "INSERT INTO threads (id, title, user_title, harness, cwd, project, worktree,
                        parent, parent_environment, updated_at, model, thinking)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    id_key,
                    title,
                    user_title,
                    source.harness,
                    source.cwd,
                    source.project,
                    source.worktree,
                    parent_key,
                    source.parent_environment,
                    now_value,
                    source.model,
                    source.thinking,
                )
                .execute(&mut **tx)
                .await?;
                session_store::save(tx, new_thread, &session).await?;
                session_store::save_additional_directories(
                    tx,
                    new_thread,
                    &source.additional_directories,
                )
                .await?;
                let entry_map = transcript::clone_entries(
                    tx,
                    source_id,
                    new_thread,
                    session_id_for_clone.as_deref(),
                )
                .await?;
                runs::clone_settled_runs(tx, source_id, new_thread, &entry_map).await?;
                tx.after(move || ws.relist(new_thread));
                Ok(Launched {
                    thread: new_thread,
                    run: None,
                })
            })
            .await
    }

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
        let delivery = match self.accept_launch(&ctx, &mut args).await? {
            Accepted::Replayed(launched) => return Ok(launched),
            Accepted::New(delivery) => delivery,
        };
        let request = LaunchRequest {
            ctx,
            args,
            delivery,
        };
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move { workspace.place_and_launch(request).await })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Chooses and holds where a launch runs, then records it. Runs as a
    /// tracked job, so a worktree or scratch directory whose launch does not
    /// commit is always discarded.
    async fn place_and_launch(
        self: &Arc<Self>,
        mut request: LaunchRequest,
    ) -> Result<Launched, Error> {
        let thread = request.args.child.unwrap_or_else(ThreadId::new);
        let parent = match request.args.parent {
            Some(parent) if request.ctx.delegator().is_none() => {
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
        let site = if let Some(shared) = request.inherit_placement(placed) {
            LaunchSite::Checkout(self.hold(shared).await?)
        } else if request.args.placement.project.is_none()
            && request.args.placement.worktree.is_none()
        {
            // Without a project there is no checkout to choose.
            LaunchSite::Scratch(self.scratch_dir(thread).await?)
        } else {
            // With a project, `place` resolves an inherited (`None`) target.
            let named = request.args.placement.project.clone();
            let (project, source) = child_worktree(named.as_deref(), placed)?;
            let project = project.to_owned();
            let source = source.to_owned();
            request.args.placement.project = Some(project.clone());
            let args = &request.args;
            let title = args.title.clone().unwrap_or_else(|| {
                from_prompt(args.prompt.as_ref().map_or("", |prompt| &prompt.text))
            });
            let target = args.placement.checkout();
            LaunchSite::Checkout(
                self.place(&project, Path::new(&source), &target, &title)
                    .await?,
            )
        };
        self.launch_in(request, thread, site).await
    }

    /// Keys the launch by its request ID and returns what an earlier launch
    /// under that key produced, if one was accepted. Runs before resolving
    /// mutable placement defaults or preparing a checkout; the accepting
    /// transaction checks again for racing launches.
    async fn accept_launch(
        &self,
        ctx: &CallCtx,
        args: &mut LaunchThread,
    ) -> Result<Accepted, Error> {
        let Some(id) = args.request_id.take() else {
            return Ok(Accepted::New(None));
        };
        let delivery = Delivery::new(RequestKey::from_ctx(ctx, id), Operation::Launch, args)?;
        let (delivery, replay) = self
            .db
            .read(async move |db| {
                let replay = delivery.accepted(db).await?;
                Ok((delivery, replay))
            })
            .await?;
        Ok(replay.map_or_else(|| Accepted::New(Some(delivery)), Accepted::Replayed))
    }

    /// Records a launched thread at `site`, or returns the thread an earlier
    /// request with the same ID launched. A checkout or directory the launch
    /// created is discarded unless this launch's own row now runs in it.
    async fn launch_in(
        self: &Arc<Self>,
        request: LaunchRequest,
        thread: ThreadId,
        site: LaunchSite,
    ) -> Result<Launched, Error> {
        let checkout = site.checkout()?;
        let ws = Arc::clone(self);
        let written = self
            .db
            .write(async move |tx| {
                if let Some(delivery) = &request.delivery
                    && let Some(found) = delivery.accepted(tx).await?
                {
                    return Ok(Recorded::Replayed(found));
                }
                request.create_thread(tx, &ws, thread, &checkout).await?;
                let run = request.queue_prompt(tx, thread).await?;
                if let Some(delivery) = &request.delivery {
                    delivery.accept(tx, Launched { thread, run }).await?;
                }
                tx.after(move || {
                    ws.relist(thread);
                    if run.is_none() {
                        ws.prepare(thread);
                    } else {
                        ws.wake(thread);
                    }
                });
                Ok(Recorded::New(Launched { thread, run }))
            })
            .await;
        match (written, site) {
            (Ok(Recorded::New(launched)), site) => {
                drop(site);
                Ok(launched)
            }
            (Ok(Recorded::Replayed(launched)), LaunchSite::Checkout(placement)) => {
                placement.discard(&self.worktrees).await;
                Ok(launched)
            }
            // The earlier launch's thread runs in this same directory.
            (Ok(Recorded::Replayed(launched)), LaunchSite::Scratch(_)) => Ok(launched),
            (Err(error), LaunchSite::Checkout(placement)) => {
                placement.discard(&self.worktrees).await;
                Err(error)
            }
            (Err(error), LaunchSite::Scratch(scratch)) => {
                scratch.discard().await;
                Err(error)
            }
        }
    }

    /// Sends input to a thread, steering a running turn. If user input is
    /// already waiting to start, appends to it so everything reaches the agent
    /// as one prompt. Without a prompt, asks the agent to continue where it
    /// stopped.
    pub(crate) async fn send(
        self: &Arc<Self>,
        ctx: &CallCtx,
        mut args: SendInput,
    ) -> Result<Sent, Error> {
        let thread = args.thread;
        let delivery = args
            .request_id
            .take()
            .map(|id| Delivery::new(RequestKey::from_ctx(ctx, id), Operation::Send, &args))
            .transpose()?;
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                if let Some(delivery) = &delivery
                    && let Some(accepted) = delivery.accepted(tx).await?
                {
                    // The digest covers the operation and thread, so this
                    // is a send to this thread, which always queues a run.
                    let run = accepted
                        .run
                        .ok_or_else(|| Error::corrupt("an accepted send recorded no run"))?;
                    return Ok(Sent { run });
                }
                let steer = runs::active_run_from(tx, thread).await?;
                let run = if let Some(prompt) = &args.prompt {
                    blobs::validate_prompt(tx, prompt).await?;
                    runs::enqueue_user_input(tx, thread, prompt, steer).await?
                } else {
                    let resume = Prompt::new(runs::RESUME_PROMPT);
                    runs::enqueue(
                        tx,
                        thread,
                        NewRun {
                            origin: Origin::Resume,
                            steers: steer,
                            ..NewRun::new(&resume)
                        },
                    )
                    .await?
                };
                if let Some(delivery) = &delivery {
                    delivery
                        .accept(
                            tx,
                            Launched {
                                thread,
                                run: Some(run),
                            },
                        )
                        .await?;
                }
                if let Some(active) = steer {
                    requests::withdraw_pending(tx, Some(active), Withdrawal::Steered).await?;
                }
                tx.after(move || {
                    ws.relist(thread);
                    ws.wake(thread);
                });
                Ok(Sent { run })
            })
            .await
    }

    /// Stops what `args.scope` covers, recording the stop intent for the
    /// running attempt. Returns once that intent is committed; the harness may
    /// still be ending its turn, which a thread watch or `thread.wait`
    /// observes.
    pub(crate) async fn stop(self: &Arc<Self>, args: StopThread) -> Result<Stopped, Error> {
        let StopThread { thread, scope } = args;
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                require_thread(tx, thread).await?;
                if let StopScope::Run { run } = scope {
                    runs::require_run(tx, thread, run).await?;
                }
                let cancellation = runs::cancel(tx, thread, scope).await?;
                if let Some(prompt) = &cancellation.returned_prompt {
                    drafts::append_to_thread(tx, thread, prompt).await?;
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
                    Some(run) => Some(runs::require_run(tx, thread, run).await?),
                    None => runs::latest_run(tx, thread).await?,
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
                let delegations =
                    scope == StopScope::All && delegations::stop_delegations_of(tx, thread).await?;
                let working = runs::is_working(tx, thread).await?;
                tx.after(move || {
                    if !working {
                        ws.withdraw(thread);
                    }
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

    /// Decides the caller's keyed delivery to `args.thread` as cancelled,
    /// unless one was accepted first; then stops the run it queued. The
    /// decision commits on the writer that accepts launches and sends, so a
    /// delivery still on its way is refused once this returns
    /// [`DeliveryCancelled::Fenced`]. Repeating it repeats the same decision.
    pub(crate) async fn cancel_delivery(
        self: &Arc<Self>,
        ctx: &CallCtx,
        args: CancelDelivery,
    ) -> Result<DeliveryCancelled, Error> {
        let CancelDelivery { thread, request_id } = args;
        let key = RequestKey::from_ctx(ctx, request_id);
        let decided = self
            .db
            .write(async move |tx| deliveries::cancel(tx, &key, thread).await)
            .await?;
        let launched = match decided {
            Cancellation::Fenced => return Ok(DeliveryCancelled::Fenced),
            Cancellation::Accepted(launched) => launched,
        };
        if let Some(run) = launched.run {
            let stop = StopThread {
                thread: launched.thread,
                scope: StopScope::Run { run },
            };
            match self.stop(stop).await {
                // The run or its thread is gone, so nothing is left to stop.
                Err(error) if error.rejected() => {}
                Err(error) => return Err(error),
                Ok(_) => {}
            }
        }
        Ok(DeliveryCancelled::Accepted { launched })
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

    pub(crate) async fn update(
        self: &Arc<Self>,
        args: UpdateThread,
    ) -> Result<viz_protocol::Revisioned<ThreadUpdated>, Error> {
        let UpdateThread {
            thread,
            title,
            project,
        } = args;
        let changes = Changes { title, project };
        let ws = Arc::clone(self);
        self.db
            .write_revisioned(async move |tx| {
                let record = StoredThread::require(tx, thread).await?;
                let in_worktree = record.worktree.is_some();
                let current = record.metadata();
                if let Patch::Set(project) = &changes.project {
                    projects::StoredProject::require(tx, project).await?;
                }
                let harness = record.saved_session().title;
                let prompt = match changes.title {
                    Patch::Clear => runs::latest_prompt(tx, thread).await?,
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
                Ok(thread_updated(&current, &updated))
            })
            .await
    }

    /// Deletes a thread, and with `remove_worktree` the clean worktree viz
    /// created for it once its harness has stopped. Runs as a tracked job so
    /// a committed deletion always goes on to remove the worktree.
    pub(crate) async fn delete(
        self: &Arc<Self>,
        thread: ThreadId,
        remove_worktree: bool,
    ) -> Result<ThreadDeleted, Error> {
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move { workspace.delete_now(thread, remove_worktree).await })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Deletes the thread; a worktree removal that fails after the commit is
    /// reported, not raised, since the deletion itself stands.
    async fn delete_now(
        self: &Arc<Self>,
        thread: ThreadId,
        remove_worktree: bool,
    ) -> Result<ThreadDeleted, Error> {
        let removal = if remove_worktree {
            Some(self.prepare_deletion(thread).await?)
        } else {
            None
        };
        let binding = self
            .delete_record(
                thread,
                removal.as_ref().map(|removal| removal.path.as_str()),
            )
            .await?;
        self.housekeep(&binding, Housekeeping::Delete);
        if let Err(error) = tokio::fs::remove_dir_all(self.attachment_dir(thread)).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%thread, error = &error as &dyn std::error::Error, "removing materialized thread attachments");
        }
        let Some(removal) = removal else {
            return Ok(ThreadDeleted::Kept);
        };
        match git::remove(&self.worktrees, &removal.path, false).await {
            Ok(()) => Ok(ThreadDeleted::Removed { path: removal.path }),
            Err(error) => {
                tracing::warn!(
                    path = %removal.path,
                    error = &error as &dyn std::error::Error,
                    "removing a deleted thread's worktree"
                );
                Ok(ThreadDeleted::RemovalFailed {
                    path: removal.path,
                    error: viz_rpc::report(&error),
                })
            }
        }
    }

    /// Stops the harness and checks a managed worktree before its deletion
    /// commits. A removal that fails after the commit only leaves the
    /// directory behind; `.git` still lists it for an explicit retry.
    async fn prepare_deletion(&self, thread: ThreadId) -> Result<Removal, Error> {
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
        let reservation = self.reservations.try_acquire(PathBuf::from(&path)).await?;
        if !git::managed(&self.worktrees, &path).await {
            return Err(PlacementRejection::Unmanaged(path).into());
        }
        self.db
            .read(async move |db| runs::require_idle(db, thread).await)
            .await?;
        let unused = path.clone();
        self.db
            .read(async move |db| Self::require_unused(db, &unused, Some(thread)).await)
            .await?;
        self.close_thread(thread).await?;
        git::require_clean(&path).await?;
        Ok(Removal {
            path,
            _reservation: reservation,
        })
    }

    async fn close_thread(&self, thread: ThreadId) -> Result<(), Error> {
        let (reply, closed) = oneshot::channel();
        self.post(thread, ThreadMsg::Close(reply));
        thread_closed(closed).await
    }

    async fn delete_record(
        self: &Arc<Self>,
        thread: ThreadId,
        worktree: Option<&str>,
    ) -> Result<Binding, Error> {
        let (reply, closed) = oneshot::channel();
        let ws = Arc::clone(self);
        let worktree = worktree.map(str::to_owned);
        let binding = self
            .db
            .write(async move |tx| {
                let binding = StoredThread::require(tx, thread).await?.into_binding();
                if let Some(path) = worktree {
                    if binding.checkout.worktree.as_deref() != Some(path.as_str()) {
                        return Err(TitleRejection::Moved.into());
                    }
                    runs::require_idle(tx, thread).await?;
                    Self::require_unused(tx, &path, Some(thread)).await?;
                }
                delegations::release_delegations_of(tx, thread).await?;
                let thread_key = thread.stored();
                sqlx::query!("DELETE FROM deliveries WHERE thread = ?1", thread_key)
                    .execute(&mut **tx)
                    .await?;
                sqlx::query!("DELETE FROM threads WHERE id = ?1", thread_key,)
                    .execute(&mut **tx)
                    .await?;
                tx.after_views(move |views| {
                    ws.withdraw(thread);
                    ws.post(thread, ThreadMsg::Close(reply));
                    views.remove(thread);
                    ws.settled(thread);
                    ws.delegations.notify_one();
                });
                Ok(binding)
            })
            .await?;
        thread_closed(closed).await?;
        Ok(binding)
    }
}

/// Waits until the supervisor has closed a thread's task and its session.
async fn thread_closed(closed: oneshot::Receiver<()>) -> Result<(), Error> {
    closed.await.map_err(|error| {
        tracing::debug!(%error, "the thread supervisor stopped before releasing its checkout");
        supervisor_closed()
    })
}

/// What a launch's transaction recorded.
enum Recorded {
    /// This launch's thread.
    New(Launched),
    /// The thread an earlier launch with the same request ID recorded.
    Replayed(Launched),
}

/// Where a launch runs its thread, held until its row commits.
enum LaunchSite {
    /// A project checkout or worktree.
    Checkout(Placement),
    /// A projectless thread's private directory.
    Scratch(ScratchDir),
}

impl LaunchSite {
    fn checkout(&self) -> Result<Checkout, Error> {
        match self {
            Self::Checkout(placement) => Ok(placement.checkout.clone()),
            Self::Scratch(scratch) => Ok(Checkout {
                cwd: projects::path_text(&scratch.path)?.to_owned(),
                worktree: None,
            }),
        }
    }
}

/// Whether a launch is new or an earlier delivery's replay.
enum Accepted {
    Replayed(Launched),
    /// A launch to record, keyed when the caller sent a request ID.
    New(Option<Delivery>),
}

/// A launch on its way to the transaction that records it.
struct LaunchRequest {
    ctx: CallCtx,
    args: LaunchThread,
    delivery: Option<Delivery>,
}

impl LaunchRequest {
    /// Resolves where a child of a thread here runs when it asks for no
    /// worktree of its own: the parent's checkout, which is returned to share,
    /// or a project recorded in the request.
    fn inherit_placement(&mut self, placed: Option<Placed<'_>>) -> Option<Checkout> {
        let placed = placed.filter(|_| self.args.placement.worktree.is_none())?;
        let named = self.args.placement.project.clone();
        match child(named.as_deref(), Some(placed)) {
            PlacementChoice::Parent(checkout) => {
                self.args.placement.project = placed.project.map(str::to_owned);
                Some(checkout.clone())
            }
            PlacementChoice::Project(project) => {
                self.args.placement.project = Some(project.to_owned());
                None
            }
            PlacementChoice::Default => None,
        }
    }

    /// Validates the request and inserts its thread row.
    async fn create_thread(
        &self,
        db: &mut SqliteConnection,
        ws: &Workspace,
        thread: ThreadId,
        checkout: &Checkout,
    ) -> Result<(), Error> {
        let args = &self.args;
        validate_title(args.title.as_deref())?;
        validate_additional_directories(&args.additional_directories)?;
        let (harness, _) = ws.harness(args.placement.harness.as_deref())?;
        if let Some(project) = args.placement.project.as_deref() {
            projects::StoredProject::require(db, project).await?;
        }
        // A peer delegating names its thread; a parent here must exist.
        if let Some(parent) = self.local_parent() {
            require_thread(db, parent).await?;
        }
        let session = SavedSession {
            desired: args.options.clone(),
            selection: selection(
                args.placement.model.clone(),
                args.placement.thinking.clone(),
            ),
            ..SavedSession::default()
        };
        create_thread_record(
            db,
            &NewThread {
                id: thread,
                harness,
                checkout,
                project: args.placement.project.as_deref(),
                parent: args.parent,
                parent_environment: self.ctx.delegator(),
                title: args.title.as_deref(),
                additional_directories: &args.additional_directories,
                session,
            },
        )
        .await?;
        Ok(())
    }

    /// Queues the launch prompt as the thread's first run.
    async fn queue_prompt(
        &self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<Option<RunId>, Error> {
        let Some(prompt) = &self.args.prompt else {
            return Ok(None);
        };
        blobs::validate_prompt(db, prompt).await?;
        Ok(Some(runs::enqueue(db, thread, NewRun::new(prompt)).await?))
    }

    /// The parent thread when it lives in this environment, rather than on a
    /// delegating peer.
    fn local_parent(&self) -> Option<ThreadId> {
        self.args.parent.filter(|_| self.ctx.delegator().is_none())
    }
}

/// Why a thread continues in a new session whose first prompt carries its
/// earlier turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::workspace) enum Handoff {
    /// It moved away from this directory. Harnesses differ in whether a
    /// restored session follows a new one.
    Moved { from: String },
    /// The harness could not reopen the thread's session.
    Reopened,
}

/// An accepted configuration batch, pending until its thread task reports the
/// outcome.
#[derive(Debug, Clone)]
pub(in crate::workspace) struct Configuration {
    pub id: Uuid,
    pub changes: Vec<OptionChange>,
}

/// What the server keeps about a thread's ACP session. The harness's options
/// and commands are what it last reported.
#[derive(Debug, Clone, Default)]
pub(in crate::workspace) struct SavedSession {
    pub(in crate::workspace) session_id: Option<String>,
    pub(in crate::workspace) options: Vec<ConfigOption>,
    pub(in crate::workspace) commands: Vec<Command>,
    pub(in crate::workspace) subagents: Vec<SubagentInfo>,
    /// Live work the harness last reported; a restart forgets it.
    pub(in crate::workspace) work: viz_acp::Work,
    pub(in crate::workspace) desired: Desired,
    pub(in crate::workspace) configurations: Vec<Configuration>,
    pub(in crate::workspace) attachments: AttachmentCapabilities,
    pub(in crate::workspace) can_fork: bool,
    pub(in crate::workspace) usage: Option<Usage>,
    /// The harness's latest title for the session.
    pub(in crate::workspace) title: Option<String>,
    pub(in crate::workspace) selection: Option<Selection>,
    /// The earlier turns the next prompt must carry, and why.
    pub(in crate::workspace) handoff: Option<Handoff>,
}

impl SavedSession {
    /// Records the choices a configured session now holds, which replace any
    /// launch selection.
    pub(in crate::workspace) fn adopt(&mut self, desired: &Desired) {
        self.desired.clone_from(desired);
        self.selection = None;
    }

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
    }
}

#[derive(Debug)]
pub(in crate::workspace) struct Binding {
    pub(in crate::workspace) harness: String,
    pub(in crate::workspace) checkout: Checkout,
    pub(in crate::workspace) additional_directories: Vec<String>,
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
    let thread_key = thread.stored();
    let title_value = title;
    let user_value = user;
    let metadata_project = metadata.project.as_deref();
    sqlx::query!(
        "UPDATE threads SET title = ?2, user_title = ?3, project = ?4 WHERE id = ?1",
        thread_key,
        title_value,
        user_value,
        metadata_project,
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
    pub(in crate::workspace) additional_directories: Vec<String>,
    pub(in crate::workspace) project: Option<String>,
    pub(in crate::workspace) worktree: Option<String>,
    parent: Option<ThreadId>,
    parent_environment: Option<String>,
    lifecycle: Lifecycle,
    session: SavedSession,
    pub(in crate::workspace) model: Option<String>,
    pub(in crate::workspace) thinking: Option<String>,
    /// Why setup failed. Its presence is the failure flag.
    setup_failure: Option<SetupFailure>,
}

/// The raw row shape before ids, lifecycles, and the session are decoded.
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
    model: Option<String>,
    thinking: Option<String>,
    settled_at: Option<i64>,
    session_id: Option<String>,
    session_images: i64,
    session_title: Option<String>,
    context_used: Option<i64>,
    context_size: Option<i64>,
    selection_model: Option<String>,
    selection_thinking: Option<String>,
    handoff: Option<String>,
    handoff_from: Option<String>,
    setup_failure_reason: Option<String>,
    setup_failure_detail: Option<String>,
    session_audio: i64,
    session_can_fork: i64,
}

impl ThreadRow {
    async fn into_stored(self, db: &mut SqliteConnection) -> Result<StoredThread, Error> {
        let id = ThreadId::from_stored(&self.id)?;
        let session = session_store::load(
            db,
            id,
            SessionColumns {
                session_id: self.session_id,
                images: self.session_images,
                audio: self.session_audio,
                can_fork: self.session_can_fork,
                title: self.session_title,
                context_used: self.context_used,
                context_size: self.context_size,
                selection_model: self.selection_model,
                selection_thinking: self.selection_thinking,
                handoff: self.handoff,
                handoff_from: self.handoff_from,
            },
        )
        .await?;
        let additional_directories = session_store::additional_directories(db, id).await?;
        Ok(StoredThread {
            id,
            title: self.title,
            user_title: self.user_title != 0,
            harness: self.harness,
            cwd: self.cwd,
            additional_directories,
            project: self.project,
            worktree: self.worktree,
            parent: self
                .parent
                .as_deref()
                .map(ThreadId::from_stored)
                .transpose()?,
            parent_environment: self.parent_environment,
            lifecycle: lifecycle_of(self.settled_at, self.archived, self.unread),
            session,
            model: self.model,
            thinking: self.thinking,
            setup_failure: session_store::setup_failure(
                self.setup_failure_reason,
                self.setup_failure_detail,
            )?,
        })
    }
}

fn lifecycle_of(settled_at: Option<i64>, archived: i64, unread: i64) -> Lifecycle {
    Lifecycle {
        standing: settled_at.map_or(Standing::Open, |at| Standing::Settled { at }),
        archived: archived != 0,
        unread: unread != 0,
    }
}

/// The columns of a `threads` row a summary shows.
#[derive(Debug, sqlx::FromRow)]
struct SummaryRow {
    id: Vec<u8>,
    title: String,
    harness: String,
    project: Option<String>,
    worktree: Option<String>,
    parent: Option<Vec<u8>>,
    parent_environment: Option<String>,
    archived: i64,
    unread: i64,
    updated_at: i64,
    model: Option<String>,
    thinking: Option<String>,
    settled_at: Option<i64>,
    last_input_at: Option<i64>,
    setup_failed: i64,
}

impl SummaryRow {
    fn into_summary(self, activity: StoredActivity) -> Result<ThreadSummary, Error> {
        let run_activity = if activity.working {
            RunActivity::Active
        } else {
            RunActivity::Idle {
                last_end: activity.last,
            }
        };
        Ok(ThreadSummary {
            id: ThreadId::from_stored(&self.id)?,
            title: self.title,
            parent: self
                .parent
                .as_deref()
                .map(ThreadId::from_stored)
                .transpose()?,
            parent_environment: self.parent_environment,
            project: self.project,
            worktree: self
                .worktree
                .map(|path| ThreadWorktree { path, branch: None }),
            harness_name: String::new(),
            harness: self.harness,
            status: status(run_activity, self.setup_failed != 0),
            awaiting_question: activity.awaiting_question,
            waiting_on: activity.waiting_on,
            last_input_at: self.last_input_at,
            updated_at: self.updated_at,
            model: self.model,
            thinking: self.thinking,
            lifecycle: lifecycle_of(self.settled_at, self.archived, self.unread),
        })
    }
}

impl StoredThread {
    pub(in crate::workspace) async fn find(
        db: &mut SqliteConnection,
        id: ThreadId,
    ) -> Result<Option<Self>, Error> {
        let id_key = id.stored();
        let row = sqlx::query_as!(
            ThreadRow,
            "SELECT id, title, user_title, harness, cwd, project, worktree, parent,
                    parent_environment, archived, unread, model, thinking, settled_at,
                    session_id, session_images, session_title,
                    context_used, context_size, selection_model, selection_thinking, handoff,
                    handoff_from, setup_failure_reason, setup_failure_detail, session_audio,
                    session_can_fork
             FROM threads WHERE id = ?1",
            id_key,
        )
        .fetch_optional(&mut *db)
        .await?;
        match row {
            Some(row) => Ok(Some(row.into_stored(db).await?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn require(db: &mut SqliteConnection, id: ThreadId) -> Result<Self, Error> {
        Self::find(db, id).await?.ok_or(Error::NoThread(id))
    }

    /// Whether setup failed and has not succeeded since.
    pub(in crate::workspace) const fn setup_failed(&self) -> bool {
        self.setup_failure.is_some()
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
        self.session.clone()
    }

    /// The raw model id the thread last chose; see [`SavedSession::model`].
    pub(in crate::workspace) fn chosen_model(&self) -> Option<&str> {
        self.session.model()
    }

    pub(in crate::workspace) fn worktree(
        &self,
        checkouts: &git::Checkouts,
    ) -> Option<ThreadWorktree> {
        self.worktree.as_ref().map(|path| ThreadWorktree {
            path: path.clone(),
            branch: checkouts
                .get(Path::new(path))
                .and_then(git::CheckoutInfo::branch),
        })
    }

    pub(in crate::workspace) fn into_binding(self) -> Binding {
        Binding {
            session: self.session,
            harness: self.harness,
            checkout: Checkout {
                cwd: self.cwd,
                worktree: self.worktree,
            },
            additional_directories: self.additional_directories,
            project: self.project,
            parent: self.parent,
            parent_environment: self.parent_environment,
        }
    }
}

pub(in crate::workspace) async fn pending_configurations(
    db: &mut SqliteConnection,
) -> Result<Vec<(ThreadId, Uuid)>, Error> {
    session_store::pending_configurations(db).await
}

pub(in crate::workspace) async fn thread_exists(
    db: &mut SqliteConnection,
    id: ThreadId,
) -> Result<bool, Error> {
    let id_key = id.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM threads WHERE id = ?1) != 0",
        id_key,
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
    session_store::save(db, thread, session).await
}

/// Records activity on a thread now, moving its lifecycle as `change` says.
pub(in crate::workspace) async fn touch(
    db: &mut SqliteConnection,
    thread: ThreadId,
    change: impl FnOnce(&Lifecycle) -> Lifecycle,
) -> Result<(), Error> {
    let current = StoredThread::require(db, thread).await?.lifecycle();
    save_lifecycle(db, thread, &change(&current)).await?;
    let thread_key = thread.stored();
    let now_value = now();
    sqlx::query!(
        "UPDATE threads SET updated_at = ?2 WHERE id = ?1",
        thread_key,
        now_value,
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
    let thread_key = thread.stored();
    let settled_at_value = settled_at;
    let archived_value = lifecycle.archived;
    let unread_value = lifecycle.unread;
    sqlx::query!(
        "UPDATE threads SET settled_at = ?2, archived = ?3, unread = ?4 WHERE id = ?1",
        thread_key,
        settled_at_value,
        archived_value,
        unread_value,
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
    let thread_key = thread.stored();
    let title_value = title;
    sqlx::query!(
        "UPDATE threads SET title = ?2 WHERE id = ?1",
        thread_key,
        title_value,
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
    let thread_key = thread.stored();
    let reason = session_store::setup_failure_name(failure.reason);
    sqlx::query!(
        "UPDATE threads SET setup_failure_reason = ?2, setup_failure_detail = ?3 WHERE id = ?1",
        thread_key,
        reason,
        failure.detail,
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
    let thread_key = thread.stored();
    Ok(sqlx::query!(
        "UPDATE threads SET unread = 0 WHERE id = ?1 AND unread = 1",
        thread_key,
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
    let thread_key = thread.stored();
    sqlx::query_scalar!("SELECT cwd FROM threads WHERE id = ?1", thread_key,)
        .fetch_optional(db)
        .await?
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) struct NewThread<'a> {
    pub(in crate::workspace) id: ThreadId,
    pub(in crate::workspace) harness: &'a str,
    pub(in crate::workspace) checkout: &'a Checkout,
    pub(in crate::workspace) project: Option<&'a str>,
    pub(in crate::workspace) parent: Option<ThreadId>,
    pub(in crate::workspace) parent_environment: Option<&'a str>,
    pub(in crate::workspace) title: Option<&'a str>,
    pub(in crate::workspace) additional_directories: &'a [String],
    pub(in crate::workspace) session: SavedSession,
}

pub(in crate::workspace) async fn create_thread_record(
    db: &mut SqliteConnection,
    new: &NewThread<'_>,
) -> Result<ThreadId, Error> {
    let id = new.id;
    let id_key = id.stored();
    let title_value = new.title.unwrap_or_default();
    let has_title = new.title.is_some();
    let harness_value = new.harness;
    let cwd_text = new.checkout.cwd.as_str();
    let project_value = new.project;
    let worktree_value = new.checkout.worktree.as_deref();
    let parent_key = new.parent.map(StoredId::stored);
    let parent_environment_value = new.parent_environment;
    let now_value = now();
    sqlx::query!(
        "INSERT INTO threads (id, title, user_title, harness, cwd, project, worktree, parent,
            parent_environment, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        id_key,
        title_value,
        has_title,
        harness_value,
        cwd_text,
        project_value,
        worktree_value,
        parent_key,
        parent_environment_value,
        now_value,
    )
    .execute(&mut *db)
    .await?;
    session_store::save(db, id, &new.session).await?;
    session_store::save_additional_directories(db, id, new.additional_directories).await?;
    Ok(id)
}

pub(in crate::workspace) async fn thread_rows(
    db: &mut SqliteConnection,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<Vec<ThreadSummary>, Error> {
    let mut activities = activities(db, None, archived, project).await?;
    let archived_value = archived;
    let project_value = project;
    let rows = sqlx::query_as!(
        SummaryRow,
        "SELECT id, title, harness, project, worktree, parent, parent_environment, archived,
                unread, updated_at, model, thinking, settled_at, last_input_at,
                setup_failure_reason IS NOT NULL AS \"setup_failed!: i64\"
         FROM threads
         WHERE (?1 IS NULL OR archived = ?1) AND (?2 IS NULL OR project = ?2)",
        archived_value,
        project_value,
    )
    .fetch_all(db)
    .await?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let id = ThreadId::from_stored(&row.id)?;
        let activity = activities
            .remove(&id)
            .ok_or_else(|| Error::corrupt("missing thread activity"))?;
        records.push(row.into_summary(activity)?);
    }
    Ok(records)
}

/// Reads one thread's summary in constant queries for incremental deltas.
pub(in crate::workspace) async fn thread_row(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<ThreadSummary>, Error> {
    let thread_key = thread.stored();
    let row = sqlx::query_as!(
        SummaryRow,
        "SELECT id, title, harness, project, worktree, parent, parent_environment, archived,
                unread, updated_at, model, thinking, settled_at, last_input_at,
                setup_failure_reason IS NOT NULL AS \"setup_failed!: i64\"
         FROM threads WHERE id = ?1",
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let activity = activity(db, thread).await?;
    Ok(Some(row.into_summary(activity)?))
}

/// Reads persisted thread state within the caller's snapshot.
pub(in crate::workspace) async fn state_row(
    db: &mut SqliteConnection,
    thread: ThreadId,
    catalogs: &super::harnesses::Catalogs,
    waits: &super::capacity::Waits,
    checkouts: &git::Checkouts,
) -> Result<ThreadState, Error> {
    let record = StoredThread::require(db, thread).await?;
    let session = record.saved_session();
    let projected = super::sessions::projected_options(&record.harness, &session, catalogs);
    let status = runs::read_status(db, thread, record.setup_failed()).await?;
    let requests = requests::pending_requests(db, thread).await?;
    let worktree = record.worktree(checkouts);
    Ok(ThreadState {
        harness: record.harness,
        project: record.project,
        worktree,
        cwd: record.cwd,
        additional_directories: record.additional_directories,
        status,
        options: projected.unwrap_or(session.options),
        commands: session.commands,
        attachments: session.attachments,
        can_fork: session.can_fork,
        subagents: session.subagents,
        background: session.work.background,
        cancellable: session.work.cancellable,
        usage: session.usage,
        live: None,
        requests,
        requests_next: None,
        setup_failure: record.setup_failure,
        capacity: waits.of(thread, status),
    })
}

#[derive(Clone, Copy)]
pub(super) struct StoredActivity {
    working: bool,
    last: Option<RunStatus>,
    waiting_on: u32,
    awaiting_question: bool,
}

/// Reads every listed thread's activity in one query, counting the tasks each
/// thread delegated that are still running.
pub(super) async fn activities(
    db: &mut SqliteConnection,
    thread: Option<ThreadId>,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<HashMap<ThreadId, StoredActivity>, Error> {
    let thread_key = thread.map(StoredId::stored);
    let archived_value = archived;
    let project_value = project;
    let rows = sqlx::query!(
        "SELECT t.id,
            EXISTS (SELECT 1 FROM runs WHERE thread = t.id AND status IN ('queued', 'running'))
                AS \"working!: bool\",
            (SELECT status FROM runs WHERE thread = t.id AND end_entry IS NOT NULL
                ORDER BY end_entry DESC LIMIT 1) AS last,
            (SELECT count(DISTINCT child) FROM delegated_runs
                WHERE parent = t.id AND status IN ('pending', 'running'))
                AS \"waiting_on!: i64\",
            EXISTS (SELECT 1 FROM run_requests WHERE thread = t.id AND state_kind = 'pending')
                AS \"awaiting_question!: bool\"
         FROM threads AS t
         WHERE (?1 IS NULL OR t.id = ?1)
           AND (?2 IS NULL OR t.archived = ?2)
           AND (?3 IS NULL OR t.project = ?3)",
        thread_key,
        archived_value,
        project_value,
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
) -> Result<(Lifecycle, StoredActivity), Error> {
    let record = StoredThread::require(db, thread).await?;
    let activity = activity(db, thread).await?;
    Ok((record.lifecycle(), activity))
}

/// Whether a thread has an open run or is idle with an optional last terminal
/// run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunActivity {
    Active,
    Idle { last_end: Option<RunStatus> },
}

/// A queued or running input takes precedence over setup and prior run
/// failures.
#[must_use]
pub(crate) const fn status(activity: RunActivity, setup_failed: bool) -> ThreadStatus {
    match activity {
        RunActivity::Active => ThreadStatus::Working,
        RunActivity::Idle { last_end } => {
            if setup_failed || matches!(last_end, Some(RunStatus::Failed | RunStatus::Interrupted))
            {
                ThreadStatus::Failed
            } else {
                ThreadStatus::Idle
            }
        }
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

/// Validates additional workspace directories supplied at thread launch.
fn validate_additional_directories(directories: &[String]) -> Result<(), Error> {
    for dir in directories {
        if dir.is_empty() || !Path::new(dir).is_absolute() {
            return Err(Error::invalid(format!(
                "additional directory must be an absolute path: {dir:?}"
            )));
        }
    }
    Ok(())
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
    /// directory changes only through a move (see [`super::git`]).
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

/// After a launch without a title, use the first usable pending input.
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
pub(crate) const HANDOFF_BYTES: usize = 24 * 1024;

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
/// Room for pending requests in a thread-state notification.
const STATE_REQUESTS_BYTES: usize = 768 * limits::KIB;
/// Applies the thread-state projection in place.
pub(in crate::workspace) fn project(state: &mut ThreadState) {
    let requests = std::mem::take(&mut state.requests);
    let (requests, requests_next) = request_page(requests, usize::MAX, STATE_REQUESTS_BYTES);
    state.requests = requests;
    state.requests_next = requests_next;
}

/// Projects one request body to [`REQUEST_BYTES`]. A form that does not fit
/// becomes a message preview; it is never a fabricated schema that could be
/// mistaken for one the harness supplied.
pub(in crate::workspace) fn request(mut request: RunRequest) -> RunRequest {
    if serialized_len(&request) <= REQUEST_BYTES {
        return request;
    }
    let RequestBodyView::Inline(body) = &request.body else {
        // Requests are stored inline and projected once. A deferred body is
        // already bounded and never re-enters this projection.
        return request;
    };
    request.body = RequestBodyView::Deferred {
        message_preview: truncate_owned(body.message(), limits::KIB),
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
    let mut used: usize = 0;
    for request in requests {
        let request = self::request(request);
        let bytes = serialized_len(&request).saturating_add(1);
        if page.len() >= limit || (!page.is_empty() && used.saturating_add(bytes) > budget) {
            let next = page.last().map(|request| request.id);
            return (page, next);
        }
        used += bytes;
        page.push(request);
    }
    (page, None)
}

#[cfg(test)]
mod tests {
    use viz_protocol::{HarnessRequestId, RequestBody, RunId, ThreadId, ThreadStatus};

    use super::*;

    const THREAD: ThreadId = ThreadId::from_u128(1);

    fn request(id: u128, description_bytes: usize) -> RunRequest {
        RunRequest {
            id: HarnessRequestId::from_u128(id),
            thread: THREAD,
            run: RunId::from_u128(id),
            created_at: 0,
            body: RequestBodyView::Inline(RequestBody::Question {
                message: "answer".into(),
                fields: vec![viz_protocol::QuestionField {
                    name: "answer".into(),
                    title: "answer".into(),
                    description: Some("x".repeat(description_bytes)),
                    required: false,
                    kind: viz_protocol::FieldKind::Text,
                    options: Vec::new(),
                }],
            }),
            state: viz_protocol::RequestState::Pending,
        }
    }

    fn state(requests: Vec<RunRequest>) -> ThreadState {
        ThreadState {
            status: ThreadStatus::Working,
            harness: "echo".into(),
            project: None,
            worktree: None,
            cwd: "/tmp".into(),
            additional_directories: Vec::new(),
            options: Vec::new(),
            commands: Vec::new(),
            attachments: AttachmentCapabilities::default(),
            can_fork: false,
            subagents: Vec::new(),
            background: Vec::new(),
            cancellable: Vec::new(),
            live: None,
            usage: None,
            requests,
            requests_next: None,
            setup_failure: None,
            capacity: None,
        }
    }

    #[test]
    fn a_large_pending_form_is_deferred_without_fabricating_fields() {
        let original = request(1, 300 * limits::KIB);
        let mut state = state(vec![original.clone()]);
        project(&mut state);

        assert_eq!(state.requests.len(), 1);
        let RequestBodyView::Deferred { message_preview } = &state.requests[0].body else {
            panic!("the oversized form was not deferred");
        };
        assert_eq!(message_preview, "answer");
        assert!(serialized_len(&state.requests[0]) <= REQUEST_BYTES);
        assert_eq!(state.requests_next, None);

        let full = request(1, 300 * limits::KIB);
        let RequestBodyView::Inline(RequestBody::Question { fields, .. }) = &full.body else {
            panic!("the stored request lost its full body");
        };
        assert!(serialized_len(&full) > REQUEST_BYTES);
        assert!(fields[0].description.is_some());
        let deferred = serde_json::to_value(&state.requests[0].body).expect("serialize body");
        assert!(deferred.get("deferred").is_some(), "got {deferred}");
        assert!(deferred["deferred"].get("fields").is_none());
        assert_eq!(original, full);
    }

    #[test]
    fn requests_beyond_the_state_page_are_reachable_by_cursor() {
        let requests: Vec<_> = (1..=40).map(|id| request(id, 40 * limits::KIB)).collect();
        let mut state = state(requests.clone());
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
}

impl Workspace {
    pub(crate) async fn triage(
        self: &Arc<Self>,
        request: TriageThread,
    ) -> Result<viz_protocol::Revisioned<Triaged>, Error> {
        let TriageThread { thread, action } = request;
        let ws = Arc::clone(self);
        self.db
            .write_revisioned(async move |tx| {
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
    /// Creates the private directory a projectless thread runs in, named for
    /// the thread. A replayed delegated launch finds its thread's directory
    /// already there. A directory whose launch never commits is swept by
    /// reconciliation once it is older than the staging TTL.
    async fn scratch_dir(&self, thread: ThreadId) -> Result<ScratchDir, Error> {
        let path = self.scratch.join(thread.to_string());
        let reservation = self.reservations.try_acquire(path.clone()).await?;
        let created = match tokio::fs::create_dir(&path).await {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        if !created && !tokio::fs::symlink_metadata(&path).await?.is_dir() {
            return Err(Error::invalid(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        Ok(ScratchDir {
            path,
            created,
            _reservation: reservation,
        })
    }
}

impl Workspace {
    /// Reserves the scratch directory that `path` lies in, if any, and checks
    /// under that reservation that `path` still exists. Whoever adopts a
    /// scratch directory holds this through its commit, so the sweeper, which
    /// reserves the same directory before it rereads references, either sees
    /// the commit or has already removed the directory.
    pub(super) async fn hold_scratch(&self, path: &Path) -> Result<Option<Reservation>, Error> {
        let Ok(inside) = path.strip_prefix(&self.scratch) else {
            return Ok(None);
        };
        let Some(std::path::Component::Normal(name)) = inside.components().next() else {
            return Ok(None);
        };
        let reservation = self.reservations.acquire(self.scratch.join(name)).await?;
        projects::directory(path).await?;
        Ok(Some(reservation))
    }
}

/// A projectless thread's directory and the launch that created it, kept
/// reserved until the thread row commits.
struct ScratchDir {
    path: PathBuf,
    created: bool,
    _reservation: Reservation,
}

impl ScratchDir {
    /// Removes the directory, while still reserved, if its failed launch
    /// created it.
    async fn discard(self) {
        if !self.created {
            return;
        }
        if let Err(error) = tokio::fs::remove_dir_all(&self.path).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.path.display(),
                error = &error as &dyn std::error::Error,
                "removing a scratch directory whose launch failed"
            );
        }
    }
}

/// A managed worktree kept reserved from the idle check through its removal.
struct Removal {
    path: String,
    _reservation: Reservation,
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
    names: impl IntoIterator<Item = &'a str>,
) -> String {
    if let Some(requested) = requested {
        return requested.to_owned();
    }
    let names = names.into_iter().collect::<std::collections::HashSet<_>>();
    let stem = branch_stem(title);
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
