//! Project records and presentation of checked-out Git metadata.

use std::{
    env,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use viz_protocol::{ProjectId, ProjectSettings};

use super::{super::worktree, from_json, json};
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

/// One row of `projects`.
#[derive(Debug)]
pub(in crate::workspace) struct StoredProject {
    pub(in crate::workspace) path: String,
    pub(in crate::workspace) name: String,
    pub(in crate::workspace) settings: ProjectSettings,
    id: ProjectId,
    created_at: i64,
}

const COLUMNS: &str = "id, path, name, created_at, settings";

impl StoredProject {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<(Self, String)> {
        Ok((
            Self {
                id: row.get(0)?,
                path: row.get(1)?,
                name: row.get(2)?,
                created_at: row.get(3)?,
                settings: ProjectSettings::default(),
            },
            row.get(4)?,
        ))
    }

    fn decode((mut project, settings): (Self, String)) -> Result<Self, Error> {
        project.settings = from_json(&settings)?;
        Ok(project)
    }

    pub(in crate::workspace) fn find(db: &Connection, path: &str) -> Result<Option<Self>, Error> {
        db.prepare_cached(&format!("SELECT {COLUMNS} FROM projects WHERE path = ?1"))?
            .query_row([path], Self::from_row)
            .optional()?
            .map(Self::decode)
            .transpose()
    }

    pub(in crate::workspace) fn require(db: &Connection, path: &str) -> Result<Self, Error> {
        Self::find(db, path)?.ok_or_else(|| Error::NoProject(path.to_owned()))
    }

    /// Records a new project, or returns the one at `path`.
    pub(in crate::workspace) fn insert(
        db: &Connection,
        path: &str,
        name: &str,
    ) -> Result<Self, Error> {
        let project = Self {
            id: ProjectId::new(),
            path: path.to_owned(),
            name: name.to_owned(),
            created_at: super::now(),
            settings: ProjectSettings::default(),
        };
        db.execute(
            "INSERT INTO projects (id, path, name, created_at, settings) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                project.id,
                project.path,
                project.name,
                project.created_at,
                json(&project.settings)?
            ],
        )?;
        Ok(project)
    }

    pub(in crate::workspace) fn save(&self, db: &Connection) -> Result<(), Error> {
        db.execute(
            "UPDATE projects SET name = ?2, settings = ?3 WHERE path = ?1",
            params![self.path, self.name, json(&self.settings)?],
        )?;
        Ok(())
    }

    pub(in crate::workspace) fn paths(db: &Connection) -> Result<Vec<String>, Error> {
        Ok(db
            .prepare_cached("SELECT path FROM projects")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(in crate::workspace) fn into_project_row(self) -> ProjectRow {
        ProjectRow {
            id: self.id,
            path: self.path,
            name: self.name,
            created_at: self.created_at,
            settings: self.settings,
        }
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

pub(in crate::workspace) fn project_rows(db: &Connection) -> Result<Vec<ProjectRow>, Error> {
    db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM projects ORDER BY name, path"
    ))?
    .query_map([], StoredProject::from_row)?
    .map(|row| Ok(StoredProject::decode(row?)?.into_project_row()))
    .collect()
}
