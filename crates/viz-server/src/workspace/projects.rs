//! Project registry operations exposed by workspace RPCs.

use std::path::Path;

use viz_protocol::{DirectoryEdit, Patch, ProjectSettingsPatch};

use super::{
    Workspace,
    store::{self, StoredProject},
};
use crate::{error::Error, wire::Project, workspace::decisions::projects};

impl Workspace {
    pub(super) async fn create_project(
        &self,
        path: &str,
        name: Option<String>,
    ) -> Result<Project, Error> {
        if path.is_empty() || name.as_deref() == Some("") {
            return Err(Error::invalid("project path and name must not be empty"));
        }
        let canonical = store::directory(Path::new(path)).await?;
        let path = store::path_text(&canonical)?.to_owned();
        let name = name.unwrap_or_else(|| {
            canonical
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&path)
                .to_owned()
        });
        let project = self
            .db
            .write(move |tx| {
                let project = if let Some(mut project) = StoredProject::find(tx, &path)? {
                    project.settings = projects::edit(
                        project.settings,
                        ProjectSettingsPatch {
                            archived: Some(false),
                            ..ProjectSettingsPatch::default()
                        },
                    )?;
                    project.save(tx)?;
                    project
                } else {
                    StoredProject::insert(tx, &path, &name)?
                };
                Ok(project.into_project_row())
            })
            .await?;
        Ok(store::project_at(project).await)
    }

    pub(super) async fn update_project(
        &self,
        path: &str,
        name: Option<String>,
        mut changes: ProjectSettingsPatch,
    ) -> Result<(), Error> {
        if name.as_deref().is_some_and(|name| name.trim().is_empty()) {
            return Err(projects::Rejection::EmptyName.into());
        }
        if let Patch::Set(harness) = &changes.default_harness {
            self.harness(Some(harness))?;
        }
        if let Some(edit) = &mut changes.additional_directories {
            match edit {
                DirectoryEdit::Add(dir) => *dir = resolve_directory(path, dir).await?,
                DirectoryEdit::Replace(dirs) => {
                    for dir in &mut *dirs {
                        *dir = resolve_directory(path, dir).await?;
                    }
                    dirs.sort_unstable();
                    dirs.dedup();
                }
                DirectoryEdit::Remove(_) => {}
            }
        }
        let path = path.to_owned();
        self.db
            .write(move |tx| {
                let mut project = StoredProject::require(tx, &path)?;
                project.settings = projects::edit(project.settings, changes)?;
                if let Some(name) = name {
                    project.name = name;
                }
                project.save(tx)?;
                Ok(())
            })
            .await
    }

    pub(super) async fn remove_project(&self, project: &str) -> Result<(), Error> {
        let project = project.to_owned();
        self.db
            .write(move |tx| {
                StoredProject::require(tx, &project)?;
                tx.execute("DELETE FROM projects WHERE path = ?1", [&project])?;
                Ok(())
            })
            .await
    }
}

/// Resolves an added or replaced additional directory against the project
/// checkout. Removals use the stored text unchanged.
async fn resolve_directory(project: &str, directory: &str) -> Result<String, Error> {
    let candidate = Path::new(directory);
    let absolute = if candidate.starts_with("~") {
        candidate.to_owned()
    } else {
        Path::new(project).join(candidate)
    };
    let resolved = store::directory(&absolute).await?;
    Ok(store::path_text(&resolved)?.to_owned())
}
