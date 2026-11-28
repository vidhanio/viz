//! Project records and presentation of checked-out Git metadata.

use std::{
    env,
    path::{Path, PathBuf},
};

use toasty::{Executor, Json, Model};
use viz_protocol::{ProjectId, ProjectSettings};

use super::super::{
    sql::{Conn, row},
    store::from_json,
    worktree,
};
use crate::{
    error::Error,
    wire::{Project, ThreadWorktree},
};

pub(in crate::workspace) async fn directory(path: &Path) -> Result<PathBuf, Error> {
    let path = if let Ok(rest) = path.strip_prefix("~") {
        PathBuf::from(env::var_os("HOME").ok_or_else(|| Error::invalid("HOME is not set"))?)
            .join(rest)
    } else {
        path.to_path_buf()
    };
    let canonical = tokio::fs::canonicalize(&path)
        .await
        .map_err(|e| Error::invalid(format!("cannot read directory {}: {e}", path.display())))?;
    let metadata = tokio::fs::metadata(&canonical).await?;
    if !metadata.is_dir() {
        return Err(Error::invalid(format!(
            "not a directory: {}",
            path.display()
        )));
    }
    Ok(canonical)
}

pub(in crate::workspace) fn path_text(path: &Path) -> Result<&str, Error> {
    path.to_str()
        .ok_or_else(|| Error::invalid("working directory is not UTF-8"))
}

#[derive(Debug, Model)]
#[table = "projects"]
pub(in crate::workspace) struct StoredProject {
    #[key]
    pub(in crate::workspace) path: String,
    #[unique]
    id: Vec<u8>,
    pub(in crate::workspace) name: String,
    created_at: i64,
    #[column(type = text)]
    pub(in crate::workspace) settings: Json<ProjectSettings>,
}

impl StoredProject {
    pub(in crate::workspace) async fn require(
        db: &mut dyn Executor,
        path: &str,
    ) -> Result<Self, Error> {
        Self::filter_by_path(path)
            .first()
            .exec(db)
            .await?
            .ok_or_else(|| Error::NoProject(path.to_owned()))
    }

    pub(in crate::workspace) fn into_project_row(self) -> Result<ProjectRow, Error> {
        Ok(ProjectRow {
            id: ProjectId::from_uuid(uuid::Uuid::from_slice(&self.id).map_err(Error::corrupt)?),
            path: self.path,
            name: self.name,
            created_at: self.created_at,
            settings: self.settings.0,
        })
    }
}

/// Persisted project row fetched synchronously from SQLite before async Git
/// enrichment runs outside any database lock.
#[derive(Debug)]
pub(in crate::workspace) struct ProjectRow {
    pub(in crate::workspace) id: ProjectId,
    pub(in crate::workspace) path: String,
    pub(in crate::workspace) name: String,
    pub(in crate::workspace) created_at: i64,
    pub(in crate::workspace) settings: ProjectSettings,
}

pub(in crate::workspace) fn require_project(db: &Conn, path: &str) -> Result<String, Error> {
    let Some(mut found) = row(
        db,
        "SELECT path FROM projects WHERE path = ?1",
        [path.into()],
    )?
    else {
        return Err(Error::NoProject(path.to_owned()));
    };
    found.str(0)
}

pub(in crate::workspace) fn project_row(db: &Conn, path: &str) -> Result<ProjectRow, Error> {
    let mut row = row(
        db,
        "SELECT id, name, created_at, settings FROM projects WHERE path = ?1",
        [path.into()],
    )?
    .ok_or_else(|| Error::NoProject(path.to_owned()))?;
    let settings: ProjectSettings = from_json(&row.str(3)?)?;
    Ok(ProjectRow {
        id: row.id(0)?,
        path: path.to_owned(),
        name: row.str(1)?,
        created_at: row.i64(2)?,
        settings,
    })
}

/// A project with its checkout's Git state (runs outside any SQLite closure).
pub(in crate::workspace) async fn project_at(row: ProjectRow) -> Project {
    let checkout = worktree::head(Path::new(&row.path)).await;
    Project {
        id: row.id,
        settings: row.settings,
        git: checkout.is_some(),
        branch: checkout.flatten(),
        path: row.path,
        name: row.name,
        created_at: row.created_at,
    }
}

/// A thread's worktree, with its branch read from disk (runs outside any
/// SQLite closure).
pub(in crate::workspace) async fn thread_worktree(path: Option<String>) -> Option<ThreadWorktree> {
    let path = path?;
    Some(ThreadWorktree {
        branch: worktree::head(Path::new(&path)).await.flatten(),
        path,
    })
}

pub(in crate::workspace) async fn project_rows(
    db: &mut dyn Executor,
) -> Result<Vec<ProjectRow>, Error> {
    let fields = StoredProject::fields();
    StoredProject::all()
        .order_by((fields.name().asc(), fields.path().asc()))
        .exec(db)
        .await?
        .into_iter()
        .map(StoredProject::into_project_row)
        .collect()
}
