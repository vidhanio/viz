//! Private folders for threads that run outside any project.

use std::path::{Path, PathBuf};

use sqlx::SqliteConnection;
use tokio_util::sync::CancellationToken;

use super::{OpenError, Workspace, canonical, projects, store};
use crate::{error::Error, workspace::decisions::placement};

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
        let date = jiff::Timestamp::from_millisecond(store::now())
            .map_err(|_| Error::invalid("invalid scratch creation time"))?
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date()
            .to_string();
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let path = self
            .scratch
            .join(placement::scratch_name(&date, title, &suffix[..8]));
        let cwd = projects::path_text(&path)?.to_owned();
        let cwd = self
            .db
            .write(async move |tx| {
                let now = store::now();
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
