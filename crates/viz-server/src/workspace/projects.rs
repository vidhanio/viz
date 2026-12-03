//! Project registry operations exposed by workspace RPCs.

use std::{path::Path, sync::Arc};

use viz_protocol::{Patch, ProjectSettingsPatch, ThreadId};

use super::{
    Workspace,
    store::{self, StoredProject},
};
use crate::{error::Error, wire::Project, workspace::decisions::projects};

impl Workspace {
    pub(super) async fn create_project(
        self: &Arc<Self>,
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
        let ws = Arc::clone(self);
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
                tx.after(move || ws.project_changed(path));
                Ok(project.into_project_row())
            })
            .await?;
        Ok(store::project_at(project).await)
    }

    pub(super) async fn update_project(
        self: &Arc<Self>,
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
        if let Some(dirs) = &mut changes.additional_directories {
            for dir in dirs.iter_mut() {
                let candidate = Path::new(dir);
                let absolute = if candidate.starts_with("~") {
                    candidate.to_owned()
                } else {
                    Path::new(path).join(candidate)
                };
                store::path_text(&store::directory(&absolute).await?)?.clone_into(dir);
            }
            dirs.sort_unstable();
            dirs.dedup();
        }
        let path = path.to_owned();
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let mut project = StoredProject::require(tx, &path)?;
                project.settings = projects::edit(project.settings, changes)?;
                if let Some(name) = name {
                    project.name = name;
                }
                project.save(tx)?;
                tx.after(move || ws.project_changed(path));
                Ok(())
            })
            .await
    }

    pub(super) async fn remove_project(self: &Arc<Self>, project: &str) -> Result<(), Error> {
        let project = project.to_owned();
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                StoredProject::require(tx, &project)?;
                let threads = tx
                    .prepare("SELECT id FROM threads WHERE project = ?1")?
                    .query_map([&project], |row| row.get::<_, ThreadId>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                tx.execute("DELETE FROM projects WHERE path = ?1", [&project])?;
                tx.after(move || {
                    ws.project_removed(project);
                    for thread in threads {
                        ws.relist(thread);
                    }
                });
                Ok(())
            })
            .await
    }
}
