//! Private folders for threads that run outside any project.

use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use super::{OpenError, Workspace, canonical, reconcile::ScratchPermit, store};
use crate::{error::Error, workspace::decisions::placement};

/// A private scratch directory provisioned before inserting a projectless
/// thread, holding a [`ScratchPermit`] so periodic orphan reconciliation cannot
/// sweep it before the thread commits.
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
            tracing::warn!(error = &error as &dyn std::error::Error, path = %self.path.display(), "could not remove unused scratch folder");
        }
    }
}

pub(super) async fn discard_unused(scratch: Option<PreparedScratch>, used: bool) {
    if !used && let Some(scratch) = scratch {
        scratch.discard().await;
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
        let date = jiff::Timestamp::from_millisecond(store::now())
            .map_err(|_| Error::invalid("invalid scratch creation time"))?
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date()
            .to_string();
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let path = self
            .scratch
            .join(placement::scratch_name(&date, title, &suffix[..8]));
        let cwd = store::path_text(&path)?.to_owned();
        let permit = self.leases.lease_scratch(path.clone());
        tokio::fs::create_dir(&path).await?;
        Ok(PreparedScratch {
            path,
            cwd,
            _permit: permit,
        })
    }
}
