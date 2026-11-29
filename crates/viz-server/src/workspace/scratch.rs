//! Projectless workspaces and promotion of an existing scratch checkout.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use viz_protocol::{ProjectId, PromoteThread, PromotedThread, ThreadId};

use super::{Workspace, reconcile::ScratchPermit, store};
use crate::{error::Error, workspace::decisions::placement};

/// A private scratch directory provisioned outside any SQLite lock before
/// inserting a projectless thread, holding a [`ScratchPermit`] so periodic
/// orphan reconciliation cannot sweep it before the thread commits.
pub(super) struct PreparedScratch {
    path: PathBuf,
    pub(super) cwd: String,
    _permit: ScratchPermit,
}

impl PreparedScratch {
    /// Removes the empty scratch folder when the thread creation failed or
    /// replayed an earlier request.
    pub(super) async fn discard(self) {
        if let Err(error) = tokio::fs::remove_dir(&self.path).await {
            tracing::warn!(%error, path = %self.path.display(), "could not remove unused scratch folder");
        }
    }
}

pub(super) async fn discard_unused(scratch: Option<PreparedScratch>, used: bool) {
    if !used && let Some(scratch) = scratch {
        scratch.discard().await;
    }
}

impl Workspace {
    /// Provision a private directory outside Git for a new projectless thread
    /// before taking the database write lock.
    pub(super) async fn prepare_scratch(&self, title: &str) -> Result<PreparedScratch, Error> {
        let root = self.scratch_root().await?;
        let date = jiff::Timestamp::from_millisecond(store::now())
            .map_err(|_| Error::invalid("invalid scratch creation time"))?
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date()
            .to_string();
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let path = root.join(placement::scratch_name(&date, title, &suffix[..8]));
        let cwd = store::path_text(&path)?.to_owned();
        let permit = self.leases.lease_scratch(path.clone());
        tokio::fs::create_dir(&path).await?;
        if let Err(error) = ensure_outside_git(&path, &self.closing).await {
            let _ = tokio::fs::remove_dir(&path).await;
            return Err(error);
        }
        Ok(PreparedScratch {
            path,
            cwd,
            _permit: permit,
        })
    }

    async fn scratch_root(&self) -> Result<PathBuf, Error> {
        let state = store::directory(&self.dir).await?;
        ensure_outside_git(&state, &self.closing).await?;
        let root = state.join("scratch");
        tokio::fs::create_dir_all(&root).await?;
        let canonical = store::directory(&root).await?;
        if canonical != root {
            return Err(Error::invalid(
                "scratch root must be a directory in the state directory",
            ));
        }
        ensure_outside_git(&canonical, &self.closing).await?;
        Ok(canonical)
    }

    pub(super) async fn promote_thread(
        self: &Arc<Self>,
        args: PromoteThread,
    ) -> Result<PromotedThread, Error> {
        let root = self.scratch_root().await?;
        let thread_id = args.thread;
        let current = self
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    let binding = store::StoredThread::require(db, thread_id)
                        .await?
                        .into_binding()?;
                    Ok(placement::ScratchPromotion::decide(
                        &root,
                        &binding.checkout,
                        binding.project.as_deref(),
                    )?)
                })
            })
            .await?;
        let canonical = store::directory(Path::new(&current)).await?;
        if canonical != Path::new(&current) {
            return Err(Error::invalid("scratch folder moved"));
        }
        let requested_name = args.name;
        let current_for_tx = current.clone();
        let (project, threads) = self
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let record = store::StoredThread::require(tx, thread_id).await?;
                        let title = record.title.clone();
                        let binding = record.into_binding()?;
                        if binding.checkout.cwd != current_for_tx || binding.project.is_some() {
                            return Err(Error::invalid("thread placement changed"));
                        }
                        let name = placement::ScratchPromotion::name(requested_name, title)?;
                        let project = store::StoredProject::upsert_by_path(&current_for_tx)
                            .on_create(|create| {
                                create
                                    .id(ProjectId::new().as_uuid().as_bytes().to_vec())
                                    .name(name)
                                    .created_at(store::now())
                                    .settings(
                                        toasty::Json(viz_protocol::ProjectSettings::default()),
                                    )
                            })
                            .or_ignore()
                            .exec(tx)
                            .await?
                            .ok_or_else(|| Error::invalid("scratch folder is already a project"))?;
                        let fields = store::StoredThread::fields();
                        let filed = store::StoredThread::filter(
                            fields
                                .cwd()
                                .eq(&current_for_tx)
                                .and(fields.project().is_none()),
                        );
                        let threads = filed
                            .clone()
                            .order_by(fields.id().asc())
                            .select(fields.id())
                            .exec(tx)
                            .await?
                            .into_iter()
                            .map(|id| {
                                uuid::Uuid::from_slice(&id)
                                    .map(ThreadId::from_uuid)
                                    .map_err(Error::corrupt)
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        filed
                            .update()
                            .project(Some(current_for_tx))
                            .exec(tx)
                            .await?;
                        Ok((project.into_project_row()?, threads))
                    })
                },
                move |ws, (_, threads)| {
                    ws.project_changed(current);
                    for &thread in threads {
                        ws.relist(thread);
                    }
                },
            )
            .await?;
        let project = store::project_at(project).await;
        Ok(PromotedThread { project, threads })
    }
}

async fn ensure_outside_git(
    path: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), Error> {
    match viz_git::Repository::discover(path, cancel).await {
        Err(viz_git::Error::NotRepository) => Ok(()),
        Ok(_) => Err(Error::invalid(
            "the server state directory for scratch threads must be outside Git",
        )),
        Err(error) => Err(error.into()),
    }
}
