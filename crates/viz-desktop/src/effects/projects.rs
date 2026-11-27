//! Execute project palette requests on the selected environment.

use anyhow::Context as _;
use viz_client::{
    Client,
    protocol::{
        BrowseFolders, CancelClone, CloneId, CloneState, CreateFolder, CreateProject,
        ImportSession, InitRepository, ListHarnessSessions, ProjectSettingsPatch, PromoteThread,
        ReadClone, ReadProject, RemoveProject, StartClone, UpdateProject,
    },
};

use super::server::Session;
use crate::{model::projects::ProjectReply, update::ServerMsg};

#[derive(Debug)]
pub enum ProjectRequest {
    Browse(BrowseFolders),
    Sessions(ListHarnessSessions),
    Import(ImportSession),
    Clone(StartClone),
    CloneStatus(CloneId),
    CancelClone(CloneId),
    CreateFolder(String),
    CreateGitProject(String),
    Init(String),
    Add(String),
    Save {
        project: String,
        name: Option<String>,
        patch: Box<ProjectSettingsPatch>,
    },
    Remove(String),
    Promote(PromoteThread),
}

impl Session<'_> {
    pub(super) fn project_palette(
        &mut self,
        request: crate::model::Ticket,
        command: ProjectRequest,
    ) {
        let client = self.client.clone();
        let environment = self.environment.to_string();
        self.spawn_msg(async move {
            let result = execute(&client, command)
                .await
                .map_err(|error| error.to_string());
            ServerMsg::ProjectPalette {
                environment,
                request,
                result: Box::new(result),
            }
        });
    }
}

async fn execute(client: &Client, command: ProjectRequest) -> anyhow::Result<ProjectReply> {
    let reply = match command {
        ProjectRequest::Browse(args) => ProjectReply::Folders(client.browse_folders(&args).await?),
        ProjectRequest::Sessions(args) => ProjectReply::Sessions(client.request(&args).await?),
        ProjectRequest::Import(args) => ProjectReply::Imported(client.request(&args).await?.thread),
        ProjectRequest::Clone(args) => ProjectReply::Clone(client.start_clone(&args).await?),
        ProjectRequest::CloneStatus(id) => {
            ProjectReply::Clone(client.clone_status(&ReadClone { id }).await?)
        }
        ProjectRequest::CancelClone(id) => {
            ProjectReply::Clone(client.cancel_clone(&CancelClone { id }).await?)
        }
        ProjectRequest::CreateGitProject(path) => create_git_project(client, path).await?,
        ProjectRequest::CreateFolder(path) => {
            ProjectReply::Directory(client.create_folder(&CreateFolder { path }).await?.path)
        }
        ProjectRequest::Init(path) => {
            ProjectReply::Directory(client.init_repository(&InitRepository { path }).await?.path)
        }
        ProjectRequest::Add(path) => ProjectReply::Added(
            client
                .create_project(&CreateProject { path, name: None })
                .await?,
        ),
        ProjectRequest::Save {
            project,
            name,
            patch,
        } => save(client, &project, name.as_deref(), *patch).await?,
        ProjectRequest::Remove(project) => {
            client
                .remove_project(&RemoveProject {
                    project: project.clone(),
                })
                .await?;
            ProjectReply::Removed(project)
        }
        ProjectRequest::Promote(args) => {
            let reply = client.promote_thread(&args).await?;
            ProjectReply::Promoted {
                project: reply.project,
                threads: reply.threads,
            }
        }
    };
    if let ProjectReply::Clone(status) = &reply
        && let CloneState::Completed { project } = &status.state
    {
        let result = client
            .request(&ReadProject {
                project: project.clone(),
            })
            .await?;
        return Ok(ProjectReply::Added(result.project));
    }
    Ok(reply)
}

async fn save(
    client: &Client,
    project: &str,
    name: Option<&str>,
    patch: ProjectSettingsPatch,
) -> anyhow::Result<ProjectReply> {
    client
        .update_project(&UpdateProject {
            project: project.to_owned(),
            name: name.map(str::to_owned),
            changes: Some(patch),
        })
        .await?;
    Ok(ProjectReply::Updated(
        client
            .request(&ReadProject {
                project: project.to_owned(),
            })
            .await?
            .project,
    ))
}

async fn create_git_project(client: &Client, path: String) -> anyhow::Result<ProjectReply> {
    let folder = client.create_folder(&CreateFolder { path }).await?;
    let folder = client
        .init_repository(&InitRepository {
            path: folder.path.clone(),
        })
        .await
        .with_context(|| {
            format!(
                "Folder created at {}. Initialize Git there to continue",
                folder.path
            )
        })?;
    let result = client
        .create_project(&CreateProject {
            path: folder.path.clone(),
            name: None,
        })
        .await
        .with_context(|| {
            format!(
                "Git initialized at {}. Add that folder to finish",
                folder.path
            )
        })?;
    Ok(ProjectReply::Added(result))
}
