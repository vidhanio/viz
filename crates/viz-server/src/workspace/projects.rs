//! Project registry operations exposed by workspace RPCs.

use std::{path::Path, sync::Arc};

use toasty::Json;
use viz_protocol::{Patch, ProjectId, ProjectSettingsPatch, ThreadId};

use super::{
    Workspace,
    store::{self, StoredProject, StoredThread},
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
        let path_for_tx = path.clone();
        let project = self
            .write_and_publish(
                move |tx| {
                    Box::pin(async move {
                        let current = StoredProject::filter_by_path(&path_for_tx)
                            .first()
                            .exec(tx)
                            .await?;
                        let project = if let Some(mut project) = current {
                            let settings = projects::edit(
                                project.settings.0.clone(),
                                ProjectSettingsPatch {
                                    archived: Some(false),
                                    ..ProjectSettingsPatch::default()
                                },
                            )?;
                            project.update().settings(Json(settings)).exec(tx).await?;
                            project
                        } else {
                            StoredProject::create()
                                .id(ProjectId::new().as_uuid().as_bytes().to_vec())
                                .path(path_for_tx)
                                .name(name)
                                .created_at(store::now())
                                .settings(Json(viz_protocol::ProjectSettings::default()))
                                .exec(tx)
                                .await?
                        };
                        project.into_project_row()
                    })
                },
                move |ws, _| ws.project_changed(path),
            )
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
        let path_owned = path.to_owned();
        let path_for_tx = path_owned.clone();
        self.write_and_publish(
            move |tx| {
                Box::pin(async move {
                    let mut project = StoredProject::require(tx, &path_for_tx).await?;
                    let settings = projects::edit(project.settings.0.clone(), changes)?;
                    let name = name.unwrap_or_else(|| project.name.clone());
                    project
                        .update()
                        .name(name)
                        .settings(Json(settings))
                        .exec(tx)
                        .await?;
                    Ok(())
                })
            },
            move |ws, ()| ws.project_changed(path_owned),
        )
        .await
    }

    pub(super) async fn remove_project(self: &Arc<Self>, project: &str) -> Result<(), Error> {
        let project_owned = project.to_owned();
        let project_for_tx = project_owned.clone();
        self.write_and_publish(
            move |tx| {
                Box::pin(async move {
                    let project = StoredProject::require(tx, &project_for_tx).await?;
                    let fields = StoredThread::fields();
                    let ids = StoredThread::filter(fields.project().eq(Some(project_for_tx)))
                        .select(fields.id())
                        .exec(tx)
                        .await?;
                    project.delete().exec(tx).await?;
                    ids.into_iter()
                        .map(|id| {
                            Ok(ThreadId::from_uuid(
                                uuid::Uuid::from_slice(&id).map_err(Error::corrupt)?,
                            ))
                        })
                        .collect()
                })
            },
            move |ws, threads: &Vec<ThreadId>| {
                ws.project_removed(project_owned);
                for &thread in threads {
                    ws.relist(thread);
                }
            },
        )
        .await?;
        Ok(())
    }
}
