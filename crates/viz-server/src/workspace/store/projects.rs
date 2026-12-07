//! Project records and presentation of checked-out Git metadata.

use std::{
    env,
    path::{Path, PathBuf},
};

use crate::workspace::StoredId;
use sqlx::SqliteConnection;
use viz_protocol::{ProjectId, ProjectSettings};

use super::{from_json, json};
use crate::{error::Error, wire::Project};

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
pub(in crate::workspace) struct StoredProject {
    pub(in crate::workspace) path: String,
    pub(in crate::workspace) name: String,
    pub(in crate::workspace) settings: ProjectSettings,
    id: ProjectId,
    created_at: i64,
    git: bool,
    branch: Option<String>,
}

/// The raw row shape before ids and JSON are decoded.
#[derive(Debug, sqlx::FromRow)]
struct ProjectRow {
    id: Vec<u8>,
    path: String,
    name: String,
    created_at: i64,
    settings: String,
    git: i64,
    branch: Option<String>,
}

impl ProjectRow {
    fn into_project(self) -> Result<StoredProject, Error> {
        Ok(StoredProject {
            id: ProjectId::from_stored(&self.id)?,
            path: self.path,
            name: self.name,
            created_at: self.created_at,
            settings: from_json(&self.settings)?,
            git: self.git != 0,
            branch: self.branch,
        })
    }
}

impl StoredProject {
    pub(in crate::workspace) async fn find(
        db: &mut SqliteConnection,
        path: &str,
    ) -> Result<Option<Self>, Error> {
        let __sqlx_arg87_0 = path;
        let row = sqlx::query_as!(
            ProjectRow,
            "SELECT id, path, name, created_at, settings,
                    coalesce((SELECT is_git FROM checkouts WHERE path = projects.path), 0)
                        AS \"git!: i64\",
                    (SELECT branch FROM checkouts WHERE path = projects.path) AS branch
             FROM projects WHERE path = ?1",
            __sqlx_arg87_0,
        )
        .fetch_optional(db)
        .await?;
        row.map(ProjectRow::into_project).transpose()
    }

    pub(in crate::workspace) async fn require(
        db: &mut SqliteConnection,
        path: &str,
    ) -> Result<Self, Error> {
        Self::find(db, path)
            .await?
            .ok_or_else(|| Error::NoProject(path.to_owned()))
    }

    /// Records a new project, or returns the one at `path`.
    pub(in crate::workspace) async fn insert(
        db: &mut SqliteConnection,
        path: &str,
        name: &str,
    ) -> Result<Self, Error> {
        let project = Self {
            id: ProjectId::new(),
            path: path.to_owned(),
            name: name.to_owned(),
            created_at: super::now(),
            settings: ProjectSettings::default(),
            git: false,
            branch: None,
        };
        let __sqlx_arg88_0 = project.id.stored();
        let __sqlx_arg88_1 = project.path.clone();
        let __sqlx_arg88_2 = project.name.clone();
        let __sqlx_arg88_3 = project.created_at;
        let __sqlx_arg88_4 = json(&project.settings)?;
        sqlx::query!(
            "INSERT INTO projects (id, path, name, created_at, settings)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            __sqlx_arg88_0,
            __sqlx_arg88_1,
            __sqlx_arg88_2,
            __sqlx_arg88_3,
            __sqlx_arg88_4,
        )
        .execute(db)
        .await?;
        Ok(project)
    }

    pub(in crate::workspace) async fn save(&self, db: &mut SqliteConnection) -> Result<(), Error> {
        let __sqlx_arg89_0 = self.path.as_str();
        let __sqlx_arg89_1 = self.name.as_str();
        let __sqlx_arg89_2 = json(&self.settings)?;
        sqlx::query!(
            "UPDATE projects SET name = ?2, settings = ?3 WHERE path = ?1",
            __sqlx_arg89_0,
            __sqlx_arg89_1,
            __sqlx_arg89_2,
        )
        .execute(db)
        .await?;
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

    pub(in crate::workspace) fn into_project(self) -> Project {
        Project {
            id: self.id,
            path: self.path,
            name: self.name,
            created_at: self.created_at,
            settings: self.settings,
            git: self.git,
            branch: self.branch,
            partial: false,
        }
    }
}

pub(in crate::workspace) async fn project_rows(
    db: &mut SqliteConnection,
) -> Result<Vec<Project>, Error> {
    let rows = sqlx::query_as!(
        ProjectRow,
        "SELECT id, path, name, created_at, settings,
                coalesce((SELECT is_git FROM checkouts WHERE path = projects.path), 0) AS git,
                (SELECT branch FROM checkouts WHERE path = projects.path) AS branch
         FROM projects ORDER BY name, path",
    )
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| Ok(row.into_project()?.into_project()))
        .collect()
}
