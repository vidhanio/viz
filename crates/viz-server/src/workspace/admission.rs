//! Receiver-side admission and retraction. A receipt commits with its thread
//! and input. A tombstone prevents a delayed offer from starting work.

use std::{path::Path, sync::Arc};

use toasty::{Executor, Model};
use viz_protocol::{
    DelegateInput, Placement as TargetPlacement, RunId, TaskId, ThreadId,
    peer::{PeerAttachment, ReceiveTask, Received, RetractTask},
};

use super::{
    Workspace, attachments,
    runs::{self, NewRun},
    sql,
    store::{self, Binding, NewThread, SavedSession, StoredThread},
    worktree::{self, Placement},
};
use crate::{
    acp::Selection,
    error::{Error, RequestError},
    tasks::store::{self as task_store, LocalNew, Stored as StoredTaskRecord},
    workspace::decisions::{
        placement::{self, Place, Placed},
        tasks::{self, Admission, Delegator, Rejection, Reuse},
        titles,
    },
};

/// Input to admit a local delegated task in one SQLite write transaction.
pub(crate) struct LocalDelegation {
    pub(crate) parent: ThreadId,
    pub(crate) turn: Option<RunId>,
    pub(crate) title: String,
    pub(crate) input: DelegateInput,
    pub(crate) attachments: Vec<PeerAttachment>,
}

struct ChildThreadRequest<'a> {
    parent: ThreadId,
    origin_environment: &'a str,
    thread: Option<ThreadId>,
    target: &'a TargetPlacement,
    title: Option<&'a str>,
}

#[derive(Debug, Model)]
#[table = "task_receipts"]
#[key(environment, task)]
pub(super) struct StoredTaskReceipt {
    environment: String,
    task: Vec<u8>,
    thread: Vec<u8>,
    run: Vec<u8>,
}

#[derive(Debug, Model)]
#[table = "task_retractions"]
#[key(environment, task)]
pub(super) struct StoredTaskRetraction {
    environment: String,
    task: Vec<u8>,
}

impl StoredTaskReceipt {
    async fn read(
        db: &mut dyn Executor,
        environment: &str,
        task: TaskId,
    ) -> Result<Option<Received>, Error> {
        Self::filter_by_environment_and_task(environment, task.as_uuid().as_bytes().to_vec())
            .first()
            .exec(db)
            .await?
            .map(|receipt| {
                Ok(Received {
                    thread: ThreadId::from_uuid(
                        uuid::Uuid::from_slice(&receipt.thread).map_err(Error::corrupt)?,
                    ),
                    run: RunId::from_uuid(
                        uuid::Uuid::from_slice(&receipt.run).map_err(Error::corrupt)?,
                    ),
                })
            })
            .transpose()
    }
}

impl Workspace {
    pub(crate) async fn require_peer_receipt(
        db: &mut dyn Executor,
        environment: &str,
        thread: ThreadId,
        run: RunId,
    ) -> Result<(), Error> {
        let receipt = StoredTaskReceipt::fields();
        if StoredTaskReceipt::filter(
            receipt
                .environment()
                .eq(environment.to_owned())
                .and(receipt.thread().eq(thread.as_uuid().as_bytes().to_vec()))
                .and(receipt.run().eq(run.as_uuid().as_bytes().to_vec())),
        )
        .count()
        .exec(db)
        .await?
            == 0
        {
            return Err(
                RequestError::Forbidden("run is outside the peer's task receipts".into()).into(),
            );
        }
        Ok(())
    }

    /// Admits a local delegated task directly in one SQLite write transaction,
    /// creating the child thread, enqueuing its run, and inserting the task in
    /// `Accepted` phase without writing `payload`, `task_receipts`, or
    /// `task_retractions`.
    pub(crate) async fn admit_local(
        self: &Arc<Self>,
        args: LocalDelegation,
    ) -> Result<(StoredTaskRecord, bool), Error> {
        if args.input.thread.is_some() && args.input.placement.worktree.is_some() {
            return Err(Rejection::MovedThread.into());
        }
        let parent_id = args.parent;
        let turn = args.turn;
        let request_id = args.input.request_id.clone();
        let needs_parent_binding =
            args.input.thread.is_none() || args.input.placement.worktree.is_some();
        let precheck = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    if let Some(request_id) = request_id
                        .as_ref()
                        .map(viz_protocol::IdempotencyKey::as_str)
                        && let Some(id) =
                            task_store::find_request(tx, parent_id, request_id).await?
                    {
                        return Ok(Err(task_store::read_task(tx, id, Some(parent_id)).await?));
                    }
                    let active = runs::active_run_from(tx, parent_id).await?;
                    let stopping = match active {
                        Some(run) => task_store::is_stopping(tx, parent_id, run).await?,
                        None => false,
                    };
                    tasks::open(Delegator { active, stopping }, turn)?;
                    let binding = if needs_parent_binding {
                        Some(StoredThread::require(tx, parent_id).await?.into_binding()?)
                    } else {
                        None
                    };
                    Ok(Ok(binding))
                })
            })
            .await?;
        let parent_binding = match precheck {
            Ok(binding) => binding,
            Err(existing) => return Ok((existing, false)),
        };
        let parent = self.resolve_parent(parent_binding).await;
        let Some(target) = args.input.placement.worktree.clone() else {
            return self.admit_local_in(args, None, parent).await;
        };
        let (project, source) = placement::child_worktree(
            args.input.placement.project.as_deref(),
            parent.as_ref().map(Parent::placed),
        )?;
        let project_for_read = project.to_owned();
        self.db
            .orm_read(move |db| {
                Box::pin(async move { store::StoredProject::require(db, &project_for_read).await })
            })
            .await?;
        let (project, source) = (project.to_owned(), source.to_owned());
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move {
                let placement = workspace
                    .place(
                        &project,
                        Path::new(&source),
                        &target,
                        &titles::from_prompt(&args.input.text),
                    )
                    .await?;
                let result = workspace
                    .admit_local_in(args, Some(&placement), parent)
                    .await;
                if !matches!(result, Ok((_, true))) {
                    worktree::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    async fn admit_local_in(
        self: &Arc<Self>,
        args: LocalDelegation,
        placement: Option<&Placement>,
        parent: Option<Parent>,
    ) -> Result<(StoredTaskRecord, bool), Error> {
        let needs_scratch = args.input.thread.is_none()
            && placement.is_none()
            && placement::child_project(
                args.input.placement.project.as_deref(),
                parent.as_ref().map(Parent::placed),
            )
            .is_none();
        let scratch = if needs_scratch {
            let title = args
                .input
                .title
                .as_deref()
                .map_or_else(|| titles::from_prompt(&args.input.text), str::to_owned);
            Some(self.prepare_scratch(&title).await?)
        } else {
            None
        };
        self.admit_local_tx(args, placement, parent, scratch).await
    }

    async fn admit_local_tx(
        self: &Arc<Self>,
        args: LocalDelegation,
        placement: Option<&Placement>,
        parent: Option<Parent>,
        scratch: Option<super::scratch::PreparedScratch>,
    ) -> Result<(StoredTaskRecord, bool), Error> {
        let placement_checkout = placement.map(|p| p.checkout.clone());
        let scratch_cwd = scratch.as_ref().map(|s| s.cwd.clone());
        let ws = Arc::clone(self);
        self.db
            .orm_write(async move |mut db| {
                let result = sql::orm_transaction(&mut db, async |tx| {
                    if let Some(request_id) = args
                        .input
                        .request_id
                        .as_ref()
                        .map(viz_protocol::IdempotencyKey::as_str)
                        && let Some(id) =
                            task_store::find_request(tx, args.parent, request_id).await?
                    {
                        let existing = task_store::read_task(tx, id, Some(args.parent)).await?;
                        return Ok((existing, None, false));
                    }
                    let active = runs::active_run_from(tx, args.parent).await?;
                    let stopping = match active {
                        Some(run) => task_store::is_stopping(tx, args.parent, run).await?,
                        None => false,
                    };
                    let parent_run = tasks::open(Delegator { active, stopping }, args.turn)?;
                    let thread = ws
                        .task_thread_for(
                            tx,
                            ChildThreadRequest {
                                parent: args.parent,
                                origin_environment: &ws.environment,
                                thread: args.input.thread,
                                target: &args.input.placement,
                                title: args.input.title.as_deref(),
                            },
                            placement_checkout.as_ref(),
                            parent.as_ref(),
                            scratch_cwd.as_deref(),
                        )
                        .await?;
                    let mut prompt = viz_protocol::Prompt::new(&args.input.text);
                    for attachment in
                        attachments::copy_delegated(tx, args.parent, thread, &args.attachments)
                            .await?
                    {
                        prompt.append_attachment(attachment);
                    }
                    let run = runs::enqueue(tx, thread, NewRun::new(&prompt)).await?;
                    let id = TaskId::new();
                    let stored = task_store::insert_accepted(
                        tx,
                        LocalNew {
                            id: &id,
                            parent: args.parent,
                            parent_run,
                            environment: &ws.environment,
                            thread,
                            run,
                            title: &args.title,
                            request_id: args
                                .input
                                .request_id
                                .as_ref()
                                .map(viz_protocol::IdempotencyKey::as_str),
                        },
                    )
                    .await?;
                    Ok((stored, Some(thread), true))
                })
                .await;
                super::scratch::discard_unused(scratch, matches!(result, Ok((_, _, true)))).await;
                let (stored, child_thread, created) = result?;
                if let Some(thread) = child_thread {
                    ws.relist(thread);
                    ws.kick(thread, false);
                }
                if created {
                    ws.task_upserted(stored.id, Some(stored.parent));
                }
                Ok((stored, created))
            })
            .await
    }

    /// Resolve a worktree target before taking the write transaction, in a
    /// tracked job so a new worktree is either recorded or discarded.
    pub(crate) async fn receive(
        self: &Arc<Self>,
        args: ReceiveTask,
        principal: Option<String>,
    ) -> Result<Received, Error> {
        let Some(target) = args.target.worktree.clone() else {
            return self
                .receive_in(args, None, principal)
                .await
                .map(|(received, _)| received);
        };
        if args.thread.is_some() {
            return Err(Rejection::MovedThread.into());
        }
        let origin_env = args.origin_environment.clone();
        let task_id = args.task;
        let parent_id = args.parent;
        let local_env = self.environment.clone();
        let precheck = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    {
                        if let Some(found) =
                            StoredTaskReceipt::read(tx, &origin_env, task_id).await?
                        {
                            return Ok(Err(found));
                        }
                        let binding = if origin_env == local_env {
                            Some(StoredThread::require(tx, parent_id).await?.into_binding()?)
                        } else {
                            None
                        };
                        Ok(Ok(binding))
                    }
                })
            })
            .await?;
        let parent_binding = match precheck {
            Ok(binding) => binding,
            Err(found) => return Ok(found),
        };
        let parent = self.resolve_parent(parent_binding).await;
        let (project, source) = placement::child_worktree(
            args.target.project.as_deref(),
            parent.as_ref().map(Parent::placed),
        )?;
        let project_for_read = project.to_owned();
        self.db
            .orm_read(move |db| {
                Box::pin(async move { store::StoredProject::require(db, &project_for_read).await })
            })
            .await?;
        let (project, source) = (project.to_owned(), source.to_owned());
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move {
                let placement = workspace
                    .place(
                        &project,
                        Path::new(&source),
                        &target,
                        &titles::from_prompt(&args.text),
                    )
                    .await?;
                let result = workspace
                    .receive_in(args, Some(&placement), principal)
                    .await;
                if !matches!(result, Ok((_, true))) {
                    worktree::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result.map(|(received, _)| received)
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    async fn receive_in(
        self: &Arc<Self>,
        args: ReceiveTask,
        placement: Option<&Placement>,
        principal: Option<String>,
    ) -> Result<(Received, bool), Error> {
        let parent_binding = if args.thread.is_none() {
            let origin_env = args.origin_environment.clone();
            let task_id = args.task;
            let parent_id = args.parent;
            let local_env = self.environment.clone();
            let precheck = self
                .db
                .orm_snapshot(move |tx| {
                    Box::pin(async move {
                        {
                            if let Some(found) =
                                StoredTaskReceipt::read(tx, &origin_env, task_id).await?
                            {
                                return Ok(Err(found));
                            }
                            let binding = if origin_env == local_env {
                                Some(StoredThread::require(tx, parent_id).await?.into_binding()?)
                            } else {
                                None
                            };
                            Ok(Ok(binding))
                        }
                    })
                })
                .await?;
            match precheck {
                Ok(binding) => binding,
                Err(found) => return Ok((found, false)),
            }
        } else {
            None
        };
        let parent = self.resolve_parent(parent_binding).await;
        let needs_scratch = args.thread.is_none()
            && placement.is_none()
            && placement::child_project(
                args.target.project.as_deref(),
                parent.as_ref().map(Parent::placed),
            )
            .is_none();
        let scratch = if needs_scratch {
            let title = args
                .title
                .as_deref()
                .map_or_else(|| titles::from_prompt(&args.text), str::to_owned);
            Some(self.prepare_scratch(&title).await?)
        } else {
            None
        };
        self.receive_tx(args, placement, parent, scratch, principal)
            .await
    }

    async fn receive_tx(
        self: &Arc<Self>,
        args: ReceiveTask,
        placement: Option<&Placement>,
        parent: Option<Parent>,
        scratch: Option<super::scratch::PreparedScratch>,
        principal: Option<String>,
    ) -> Result<(Received, bool), Error> {
        let placement_checkout = placement.map(|p| p.checkout.clone());
        let scratch_cwd = scratch.as_ref().map(|s| s.cwd.clone());
        let ws = Arc::clone(self);
        self.db
            .orm_write(async move |mut db| {
                let result = sql::orm_transaction(&mut db, async |tx| {
                    let key = args.task.as_uuid().as_bytes().to_vec();
                    let found =
                        StoredTaskReceipt::read(tx, &args.origin_environment, args.task).await?;
                    let retracted = found.is_none()
                        && StoredTaskRetraction::filter_by_environment_and_task(
                            &args.origin_environment,
                            &key,
                        )
                        .count()
                        .exec(tx)
                        .await?
                            != 0;
                    match tasks::admit(found, retracted)? {
                        Admission::Replay(found) => return Ok((found, false)),
                        Admission::Create => {}
                    }
                    if args.text.is_empty() {
                        return Err(Rejection::EmptyText.into());
                    }
                    let thread = ws
                        .task_thread_for(
                            tx,
                            ChildThreadRequest {
                                parent: args.parent,
                                origin_environment: &args.origin_environment,
                                thread: args.thread,
                                target: &args.target,
                                title: args.title.as_deref(),
                            },
                            placement_checkout.as_ref(),
                            parent.as_ref(),
                            scratch_cwd.as_deref(),
                        )
                        .await?;
                    let mut prompt = viz_protocol::Prompt::new(&args.text);
                    let linked = if let Some(principal) = principal.as_deref() {
                        attachments::link_peer(tx, &ws.leases, principal, thread, &args.attachments)
                            .await?
                    } else {
                        attachments::copy_delegated(tx, args.parent, thread, &args.attachments)
                            .await?
                    };
                    for attachment in linked {
                        prompt.append_attachment(attachment);
                    }
                    let run = runs::enqueue(tx, thread, NewRun::new(&prompt)).await?;
                    StoredTaskReceipt::create()
                        .environment(args.origin_environment)
                        .task(key)
                        .thread(thread.as_uuid().as_bytes().to_vec())
                        .run(run.as_uuid().as_bytes().to_vec())
                        .exec(tx)
                        .await?;
                    Ok((Received { thread, run }, true))
                })
                .await;
                super::scratch::discard_unused(scratch, matches!(result, Ok((_, true)))).await;
                let (received, created) = result?;
                if created {
                    ws.relist(received.thread);
                    ws.kick(received.thread, false);
                }
                Ok((received, created))
            })
            .await
    }

    /// Resolves whether the local parent sits within its project repository
    /// outside any SQLite closure.
    async fn resolve_parent(&self, binding: Option<Binding>) -> Option<Parent> {
        let binding = binding?;
        let within = self.within(&binding).await;
        Some(Parent { binding, within })
    }

    /// The thread a task runs in: the child it names, or a new one in its
    /// resolved worktree or wherever [`placement::child`] places it.
    async fn task_thread_for(
        &self,
        db: &mut dyn Executor,
        request: ChildThreadRequest<'_>,
        resolved: Option<&placement::Checkout>,
        parent: Option<&Parent>,
        scratch_cwd: Option<&str>,
    ) -> Result<ThreadId, Error> {
        if let Some(thread) = request.thread {
            let binding = StoredThread::require(db, thread).await?.into_binding()?;
            tasks::reuse(Reuse {
                requested_parent: request.parent,
                origin_environment: request.origin_environment,
                target: request.target,
                parent: binding.parent,
                parent_environment: binding.parent_environment.as_deref(),
                harness: &binding.harness,
                project: binding.project.as_deref(),
            })?;
            return Ok(thread);
        }
        let placed = parent.map(Parent::placed);
        let target = request.target.project.as_deref();
        let project = placement::child_project(target, placed);
        if resolved.is_none() && request.target.worktree.is_some() {
            return Err(Error::invalid("unresolved worktree target"));
        }
        let selected = request
            .target
            .harness
            .as_deref()
            .or_else(|| parent.map(|parent| parent.binding.harness.as_str()));
        let (harness, _) = self.harness(selected)?;
        let checkout = match (
            resolved,
            project,
            scratch_cwd,
            placement::child(target, placed),
        ) {
            (Some(resolved), _, _, _) => resolved.clone(),
            (None, None, Some(cwd), _) => placement::Checkout {
                cwd: cwd.to_owned(),
                worktree: None,
            },
            (None, _, _, Place::Parent(checkout)) => checkout.clone(),
            (None, _, _, Place::Project(project)) => {
                store::StoredProject::require(db, project).await?;
                placement::Checkout {
                    cwd: project.to_owned(),
                    worktree: None,
                }
            }
            (None, _, _, Place::Default) => placement::Checkout {
                cwd: store::path_text(self.default_cwd())?.to_owned(),
                worktree: None,
            },
        };
        let session = SavedSession {
            selection: selection(
                request.target.model.clone(),
                request.target.thinking.clone(),
            ),
            ..SavedSession::default()
        };
        store::create_thread_record(
            &self.reservations,
            db,
            &NewThread {
                harness,
                checkout: &checkout,
                project,
                parent: Some(request.parent),
                parent_environment: Some(request.origin_environment),
                title: request.title,
                session,
            },
        )
        .await
    }

    pub(crate) async fn retract(&self, args: RetractTask) -> Result<Option<Received>, Error> {
        self.db
            .orm_write_tx(move |tx| {
                Box::pin(async move {
                    if let Some(found) =
                        StoredTaskReceipt::read(tx, &args.origin_environment, args.task).await?
                    {
                        return Ok(Some(found));
                    }
                    let key = args.task.as_uuid().as_bytes().to_vec();
                    StoredTaskRetraction::upsert_by_environment_and_task(
                        args.origin_environment,
                        key,
                    )
                    .or_ignore()
                    .exec(tx)
                    .await?;
                    Ok(None)
                })
            })
            .await
    }
}

/// A local parent as found on disk.
struct Parent {
    binding: Binding,
    within: bool,
}

impl Parent {
    fn placed(&self) -> Placed<'_> {
        Placed {
            project: self.binding.project.as_deref(),
            checkout: &self.binding.checkout,
            within: self.within,
        }
    }
}

pub(super) fn selection(model: Option<String>, thinking: Option<String>) -> Option<Selection> {
    (model.is_some() || thinking.is_some()).then_some(Selection { model, thinking })
}
