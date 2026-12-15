//! Projects: focused records of a name and an absolute directory.

use std::{
    env,
    path::{Path, PathBuf},
};

use sqlx::SqliteConnection;
use viz_protocol::{ProjectId, ThreadId};

use super::{Workspace, db::Tx, now};
use crate::{error::Error, wire::Project, workspace::StoredId};

pub(in crate::workspace) async fn directory(path: &Path) -> Result<PathBuf, Error> {
    let path = if let Ok(rest) = path.strip_prefix("~") {
        PathBuf::from(env::var_os("HOME").ok_or_else(|| Error::invalid("HOME is not set"))?)
            .join(rest)
    } else {
        path.to_path_buf()
    };
    let canonical = tokio::fs::canonicalize(&path)
        .await
        .map_err(|source| Error::Directory {
            path: path.clone(),
            source,
        })?;
    let metadata = tokio::fs::metadata(&canonical).await?;
    if !metadata.is_dir() {
        return Err(Error::NotADirectory(path));
    }
    Ok(canonical)
}

pub(in crate::workspace) fn path_text(path: &Path) -> Result<&str, Error> {
    path.to_str()
        .ok_or_else(|| Error::invalid("working directory is not UTF-8"))
}

/// One row of `projects`.
#[derive(Debug)]
pub(crate) struct StoredProject {
    pub(crate) path: String,
    pub(in crate::workspace) name: String,
    id: ProjectId,
}

/// The raw row shape before ids are decoded.
#[derive(Debug, sqlx::FromRow)]
struct ProjectRow {
    id: Vec<u8>,
    path: String,
    name: String,
}

impl ProjectRow {
    fn into_project(self) -> Result<StoredProject, Error> {
        Ok(StoredProject {
            id: ProjectId::from_stored(&self.id)?,
            path: self.path,
            name: self.name,
        })
    }
}

impl StoredProject {
    pub(in crate::workspace) async fn find(
        db: &mut SqliteConnection,
        path: &str,
    ) -> Result<Option<Self>, Error> {
        let path_value = path;
        let row = sqlx::query_as!(
            ProjectRow,
            "SELECT id, path, name
             FROM projects WHERE path = ?1",
            path_value,
        )
        .fetch_optional(db)
        .await?;
        row.map(ProjectRow::into_project).transpose()
    }

    pub(crate) async fn require(db: &mut SqliteConnection, path: &str) -> Result<Self, Error> {
        Self::find(db, path)
            .await?
            .ok_or_else(|| Error::NoProject(path.to_owned()))
    }

    /// Records a new project, or returns the one already at `path`.
    pub(in crate::workspace) async fn insert(
        tx: &mut Tx,
        path: &str,
        name: &str,
    ) -> Result<Self, Error> {
        let project = Self {
            id: ProjectId::new(),
            path: path.to_owned(),
            name: name.to_owned(),
        };
        let project_key = project.id.stored();
        let project_path = project.path.clone();
        let project_name = project.name.clone();
        sqlx::query!(
            "INSERT INTO projects (id, path, name, created_at) VALUES (?1, ?2, ?3, ?4)",
            project_key,
            project_path,
            project_name,
            now(),
        )
        .execute(&mut **tx)
        .await?;
        tx.dirty.project(path);
        tx.dirty.checkout_paths();
        Ok(project)
    }

    pub(in crate::workspace) async fn rename(
        &mut self,
        tx: &mut Tx,
        name: String,
    ) -> Result<(), Error> {
        if self.name == name {
            return Ok(());
        }
        self.name = name;
        let project_path = self.path.as_str();
        let project_name = self.name.as_str();
        sqlx::query!(
            "UPDATE projects SET name = ?2 WHERE path = ?1",
            project_path,
            project_name,
        )
        .execute(&mut **tx)
        .await?;
        tx.dirty.project(project_path);
        Ok(())
    }

    /// Deletes the project at `path`. The threads filed under it stay, filed
    /// under none.
    pub(in crate::workspace) async fn delete(tx: &mut Tx, path: &str) -> Result<(), Error> {
        let filed = sqlx::query_scalar!("SELECT id FROM threads WHERE project = ?1", path)
            .fetch_all(&mut **tx)
            .await?;
        let deleted = sqlx::query!("DELETE FROM projects WHERE path = ?1", path)
            .execute(&mut **tx)
            .await?
            .rows_affected();
        if deleted == 0 {
            return Ok(());
        }
        tx.dirty.project(path);
        tx.dirty.checkout_paths();
        for thread in filed {
            tx.dirty.thread(ThreadId::from_stored(&thread)?);
        }
        Ok(())
    }

    pub(in crate::workspace) async fn paths(
        db: &mut SqliteConnection,
    ) -> Result<Vec<String>, Error> {
        Ok(
            sqlx::query_scalar!("SELECT path FROM projects ORDER BY path")
                .fetch_all(db)
                .await?,
        )
    }

    pub(in crate::workspace) fn into_project(self, checkouts: &super::git::Checkouts) -> Project {
        let info = checkouts.get(Path::new(&self.path));
        Project {
            id: self.id,
            path: self.path,
            name: self.name,
            head: info.map(|info| info.head.clone()).unwrap_or_default(),
        }
    }
}

pub(in crate::workspace) async fn project_rows(
    db: &mut SqliteConnection,
    checkouts: &super::git::Checkouts,
) -> Result<Vec<Project>, Error> {
    let rows = sqlx::query_as!(
        ProjectRow,
        "SELECT id, path, name
         FROM projects ORDER BY name, path",
    )
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| Ok(row.into_project()?.into_project(checkouts)))
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Rejection {
    #[error("project name must not be empty")]
    EmptyName,
}

/// Trims a project name and rejects one that is blank.
///
/// # Errors
/// Returns [`Rejection::EmptyName`] when the name has no non-whitespace text.
pub(crate) fn validate_name(name: &str) -> Result<String, Rejection> {
    let name = name.trim();
    if name.is_empty() {
        Err(Rejection::EmptyName)
    } else {
        Ok(name.to_owned())
    }
}

impl Workspace {
    pub(crate) async fn create_project(
        &self,
        path: &str,
        name: Option<String>,
    ) -> Result<Project, Error> {
        let name = name.as_deref().map(validate_name).transpose()?;
        let canonical = directory(Path::new(path)).await?;
        let adoption = self.hold_scratch(&canonical).await?;
        let path = path_text(&canonical)?.to_owned();
        let name = name.unwrap_or_else(|| {
            canonical
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&path)
                .to_owned()
        });
        let project = self
            .db
            .write(move |mut tx| async move {
                let project = match StoredProject::find(&mut tx, &path).await? {
                    Some(project) => project,
                    None => StoredProject::insert(&mut tx, &path, &name).await?,
                };
                tx.commit(project.path)
            })
            .await?;
        drop(adoption);
        let mut observations = self.db.watch_live();
        tokio::select! {
            result = observations.wait_for(|live| live.checkouts.get(Path::new(&project)).is_none_or(|info| info.head != super::git::CheckoutHead::Pending)) => {
                drop(result.map_err(Error::corrupt)?);
            }
            () = self.closing.cancelled() => return Err(Error::WriterStopped),
        }
        self.read_project(&project).await
    }

    pub(crate) async fn rename_project(
        &self,
        path: &str,
        name: String,
    ) -> Result<viz_protocol::Revisioned<viz_protocol::Empty>, Error> {
        let name = validate_name(&name)?;
        let path = path.to_owned();
        self.db
            .write_revisioned(move |mut tx| async move {
                let mut project = StoredProject::require(&mut tx, &path).await?;
                project.rename(&mut tx, name).await?;
                tx.commit(viz_protocol::Empty {})
            })
            .await
    }

    pub(crate) async fn remove_project(&self, project: &str) -> Result<(), Error> {
        let project = project.to_owned();
        self.db
            .write(move |mut tx| async move {
                StoredProject::require(&mut tx, &project).await?;
                StoredProject::delete(&mut tx, &project).await?;
                tx.commit(())
            })
            .await
    }
}
