//! Fork a thread into a new one that shares part of its history.

use std::{path::Path, sync::Arc};

use toasty::{Executor, Json, Model};
use viz_protocol::{ForkPoint, ForkThread, Forked, Prompt, ThreadId};

use super::{
    Workspace,
    attachments::copy_attachments,
    sql,
    store::{self, Handoff, History, NewThread, SavedSession, StoredThread},
    worktree::{self, Placement},
};
use crate::{
    error::Error,
    workspace::decisions::{
        fork::{self, Transfer},
        placement::Placed,
        threads::{self, Title},
    },
};

#[derive(Debug, Model)]
#[table = "fork_requests"]
pub(super) struct StoredFork {
    #[key]
    request_id: String,
    thread: Vec<u8>,
    #[column(type = text)]
    prompt: Option<Json<Prompt>>,
}

impl StoredFork {
    async fn read(
        db: &mut dyn Executor,
        request_id: Option<&str>,
    ) -> Result<Option<Forked>, Error> {
        let Some(request_id) = request_id else {
            return Ok(None);
        };
        Self::filter_by_request_id(request_id)
            .first()
            .exec(db)
            .await?
            .map(|row| {
                Ok(Forked {
                    thread: ThreadId::from_uuid(
                        uuid::Uuid::from_slice(&row.thread).map_err(Error::corrupt)?,
                    ),
                    prompt: row.prompt.map(|prompt| prompt.0),
                })
            })
            .transpose()
    }
}

impl Workspace {
    /// A worktree is created before the fork is recorded, and removed again if
    /// the fork fails or repeats an earlier request, in a tracked job that
    /// outlives a caller who stops waiting.
    pub(super) async fn fork(self: &Arc<Self>, args: ForkThread) -> Result<Forked, Error> {
        threads::validate_title(args.title.as_deref())?;
        let Some(target) = args.worktree.clone() else {
            return self.fork_in(args, None).await.map(|(forked, _)| forked);
        };
        let source_thread = args.thread;
        let request_id = args.request_id.clone();
        let precheck = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    {
                        if let Some(found) = StoredFork::read(
                            tx,
                            request_id
                                .as_ref()
                                .map(viz_protocol::IdempotencyKey::as_str),
                        )
                        .await?
                        {
                            return Ok(Err(found));
                        }
                        let record = StoredThread::require(tx, source_thread).await?;
                        let title = record.title.clone();
                        Ok(Ok((record.into_binding()?, title)))
                    }
                })
            })
            .await?;
        let (binding, title) = match precheck {
            Ok(pair) => pair,
            Err(forked) => return Ok(forked),
        };
        let project = binding
            .project
            .clone()
            .ok_or(threads::Rejection::NoProject)?;
        let source = Placed {
            project: Some(&project),
            checkout: &binding.checkout,
            within: self.within(&binding).await,
        }
        .source(&project)
        .to_owned();
        let title = args.title.clone().unwrap_or(title);
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move {
                let placement = workspace
                    .place(&project, Path::new(&source), &target, &title)
                    .await?;
                let result = workspace.fork_in(args, Some(&placement)).await;
                if !matches!(result, Ok((_, true))) {
                    worktree::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result.map(|(forked, _)| forked)
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Record the fork, or return the one an earlier request with the same ID
    /// made (with `false`).
    async fn fork_in(
        self: &Arc<Self>,
        args: ForkThread,
        placement: Option<&Placement>,
    ) -> Result<(Forked, bool), Error> {
        let scratch = if placement.is_none() {
            let source_thread = args.thread;
            let request_id = args.request_id.clone();
            let custom_title = args.title.clone();
            let precheck = self
                .db
                .orm_snapshot(move |tx| {
                    Box::pin(async move {
                        {
                            if let Some(found) = StoredFork::read(
                                tx,
                                request_id
                                    .as_ref()
                                    .map(viz_protocol::IdempotencyKey::as_str),
                            )
                            .await?
                            {
                                return Ok(Err(found));
                            }
                            let record = StoredThread::require(tx, source_thread).await?;
                            let title = record
                                .project
                                .is_none()
                                .then(|| custom_title.unwrap_or(record.title));
                            Ok(Ok(title))
                        }
                    })
                })
                .await?;
            match precheck {
                Err(forked) => return Ok((forked, false)),
                Ok(Some(title)) => Some(self.prepare_scratch(&title).await?),
                Ok(None) => None,
            }
        } else {
            None
        };
        let result = self.fork_tx(args, placement, scratch.as_ref()).await;
        if !matches!(result, Ok((_, true)))
            && let Some(scratch) = scratch
        {
            scratch.discard().await;
        }
        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "single atomic SQLite transaction recording a forked thread, copied history, and idempotency receipt"
    )]
    async fn fork_tx(
        self: &Arc<Self>,
        args: ForkThread,
        placement: Option<&Placement>,
        scratch: Option<&super::scratch::PreparedScratch>,
    ) -> Result<(Forked, bool), Error> {
        let source = args.thread;
        let placement_checkout = placement.map(|p| p.checkout.clone());
        let scratch_cwd = scratch.map(|s| s.cwd.clone());
        let ws = Arc::clone(self);
        let (forked, created) = self
            .db
            .orm_write(async move |mut db| {
                if let Some(found) = StoredFork::read(
                    &mut db,
                    args.request_id
                        .as_ref()
                        .map(viz_protocol::IdempotencyKey::as_str),
                )
                .await?
                {
                    return Ok((found, false));
                }
                let record = StoredThread::require(&mut db, source).await?;
                let metadata = record.metadata();
                let binding = record.into_binding()?;
                let prompt = match args.point {
                    ForkPoint::Before { entry } => Some(
                        store::fork_prompt(&mut db, &ws.blobs, source, entry)
                            .await?
                            .ok_or(fork::Rejection::NotAPrompt(entry))?,
                    ),
                    ForkPoint::Head | ForkPoint::Through { .. } => None,
                };
                let (turns, last) = store::turns(&mut db, source).await?;
                let target_exists = match args.point {
                    ForkPoint::Through { entry } => {
                        store::has_entry(&mut db, source, entry).await?
                    }
                    ForkPoint::Head | ForkPoint::Before { .. } => true,
                };
                let cut = fork::cut(&turns, last, args.point, target_exists)?;
                let (harness, _) =
                    ws.harness(Some(args.harness.as_deref().unwrap_or(&binding.harness)))?;
                let same_harness = harness == binding.harness;
                let scratch_checkout = (binding.project.is_none() && placement_checkout.is_none())
                    .then(|| {
                        scratch_cwd.map(|cwd| crate::workspace::decisions::placement::Checkout {
                            cwd,
                            worktree: None,
                        })
                    })
                    .flatten();
                if binding.project.is_none()
                    && placement_checkout.is_none()
                    && scratch_checkout.is_none()
                {
                    return Err(Error::unavailable(
                        "source thread project changed during fork; retry",
                    ));
                }
                let has_placement = placement_checkout.is_some();
                let has_scratch = scratch_checkout.is_some();
                let checkout = match (placement_checkout, scratch_checkout) {
                    (Some(checkout), _) | (None, Some(checkout)) => checkout,
                    (None, None) => binding.checkout,
                };
                let native = binding
                    .session
                    .session_id
                    .clone()
                    .filter(|_| same_harness && !has_placement && !has_scratch);
                let session = SavedSession {
                    desired: if same_harness {
                        binding.session.desired
                    } else {
                        SavedSession::default().desired
                    },
                    handoff: match fork::transfer(&cut, native.is_some()) {
                        Transfer::Native => Some(Handoff::Forked { session: native }),
                        Transfer::Handoff => Some(Handoff::Forked { session: None }),
                        Transfer::Nothing => None,
                    },
                    ..SavedSession::default()
                };
                let history = History::prepare(&mut db, &ws.blobs, source, &cut).await?;
                let thread = sql::orm_transaction(&mut db, async |tx| {
                    let thread = store::create_thread_record(
                        &ws.reservations,
                        tx,
                        &NewThread {
                            harness,
                            checkout: &checkout,
                            project: binding.project.as_deref(),
                            parent: None,
                            parent_environment: None,
                            title: args.title.as_deref(),
                            session,
                        },
                    )
                    .await?;
                    let shared = history.copy_history(tx, source, thread, &cut).await?;
                    if let Some(prompt) = &prompt {
                        copy_attachments(
                            tx,
                            source,
                            thread,
                            prompt.attachments().map(|item| item.id),
                        )
                        .await?;
                    }
                    StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
                        .update()
                        .forked_from(Some(source.as_uuid().as_bytes().to_vec()))
                        .forked_at(shared.map(|id| id.as_uuid().as_bytes().to_vec()))
                        .exec(tx)
                        .await?;
                    if args.title.is_none() {
                        let title = Title::Derived(metadata.title().to_owned());
                        let metadata = threads::Metadata { title, ..metadata };
                        store::save_metadata(tx, thread, &metadata).await?;
                    }
                    if let Some(request_id) = args.request_id {
                        StoredFork::create()
                            .request_id(request_id.as_str())
                            .thread(thread.as_uuid().as_bytes().to_vec())
                            .prompt(prompt.clone().map(Json))
                            .exec(tx)
                            .await?;
                    }
                    Ok(thread)
                })
                .await?;
                drop(history);
                ws.kick(thread, true);
                Ok((Forked { thread, prompt }, true))
            })
            .await?;
        if created {
            self.relist(forked.thread);
        }
        Ok((forked, created))
    }
}
