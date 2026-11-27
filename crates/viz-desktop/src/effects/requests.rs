//! Asynchronous RPC request helpers dispatched by [`super::server::Session`].

use viz_client::{
    ContentClient, Error, Result,
    protocol::{
        EntryAnchor, HarnessOptions, ListBranches, ListEntries, ListTasks, ListWorktrees, Patch,
        ProjectSettingsPatch, Prompt, PromptRef, RetitleThread, SearchThreads, ThreadId,
        TriageThread, UpdateProject, UpdateThread,
    },
};

use super::{ProjectChange, ThreadChange, server::Session};
use crate::{
    model::{
        Checkouts, DraftAttachment,
        submission::{Submission, SubmissionKey, SubmissionOutcome},
    },
    update::ServerMsg,
};

impl Session<'_> {
    /// Relists harnesses so the model picker's catalog stays current.
    pub(super) fn refresh_harnesses(&mut self, ticket: crate::model::Ticket) {
        let client = self.client.clone();
        self.spawn_outcome(async move {
            let result = client.list_harnesses().await;
            let closed = matches!(result, Err(Error::Closed));
            let msg = ServerMsg::HarnessesSynced {
                ticket,
                result: result.map_err(|error| error.to_string()),
            };
            (Some(msg), if closed { Err(Error::Closed) } else { Ok(()) })
        });
    }

    /// `thread.access`: applies or clears a thread's access mode.
    pub(super) fn set_access(
        &mut self,
        thread: ThreadId,
        access: Option<viz_client::protocol::AccessMode>,
    ) {
        let client = self.client.clone();
        self.spawn_done(async move {
            client
                .request(&viz_client::protocol::SetThreadAccess { thread, access })
                .await
                .map(drop)
        });
    }

    pub(super) fn submit(
        &mut self,
        key: SubmissionKey,
        request: Submission,
        attachments: Vec<DraftAttachment>,
    ) {
        let client = self.client.clone();
        let content = self.content.clone();
        self.spawn_outcome(async move {
            let result = async {
                match request {
                    Submission::Launch(mut params) => {
                        params.request_id = Some(key.id.clone());
                        if let Some(prompt) = &mut params.prompt {
                            stage_into_prompt(&content, &attachments, prompt).await?;
                        }
                        client
                            .launch_thread(&params)
                            .await
                            .map(SubmissionOutcome::Created)
                    }
                    Submission::Send(mut input) => {
                        input.request_id = Some(key.id.clone());
                        stage_into_prompt(&content, &attachments, &mut input.prompt).await?;
                        client.send(&input).await.map(|_| SubmissionOutcome::Sent)
                    }
                }
            }
            .await;
            let (outcome, connection) = match result {
                Ok(outcome) => (outcome, Ok(())),
                Err(Error::Closed) => (SubmissionOutcome::Unknown, Err(Error::Closed)),
                Err(error) => (SubmissionOutcome::Rejected(error.to_string()), Ok(())),
            };
            (
                Some(ServerMsg::SubmissionFinished { key, outcome }),
                connection,
            )
        });
    }

    pub(super) fn update_thread(
        &mut self,
        op_id: Option<crate::model::Ticket>,
        thread: ThreadId,
        change: ThreadChange,
    ) {
        let client = self.client.clone();
        self.spawn_outcome(async move {
            match change {
                ThreadChange::Triage(action) => {
                    let request = TriageThread { thread, action };
                    match client.request(&request).await {
                        Ok(_) => (op_id.map(|op_id| ServerMsg::MutationOk { op_id }), Ok(())),
                        Err(error) => mutation_failure(op_id, error),
                    }
                }
                ThreadChange::Title(title) => {
                    let params = UpdateThread {
                        thread,
                        title: Some(title),
                        project: Patch::Keep,
                    };
                    match client.update_thread(&params).await {
                        Ok(()) => (op_id.map(|op_id| ServerMsg::MutationOk { op_id }), Ok(())),
                        Err(error) => mutation_failure(op_id, error),
                    }
                }
                ThreadChange::Project(project) => {
                    let params = UpdateThread {
                        thread,
                        title: None,
                        project: project.map_or(Patch::Clear, Patch::Set),
                    };
                    match client.update_thread(&params).await {
                        Ok(()) => (op_id.map(|op_id| ServerMsg::MutationOk { op_id }), Ok(())),
                        Err(error) => mutation_failure(op_id, error),
                    }
                }
            }
        });
    }

    pub(super) fn retitle_thread(&mut self, thread: ThreadId) {
        let client = self.client.clone();
        self.spawn_done(async move { client.request(&RetitleThread { thread }).await.map(drop) });
    }

    pub(super) fn project(&mut self, op_id: Option<crate::model::Ticket>, change: ProjectChange) {
        let client = self.client.clone();
        self.spawn_outcome(async move {
            let result = match &change {
                ProjectChange::Pin { id, pinned } => {
                    client
                        .update_project(&UpdateProject {
                            changes: Some(ProjectSettingsPatch {
                                pinned: Some(*pinned),
                                ..ProjectSettingsPatch::default()
                            }),
                            project: id.clone(),
                            name: None,
                        })
                        .await
                }
            };
            match result {
                Ok(()) => (op_id.map(|op_id| ServerMsg::MutationOk { op_id }), Ok(())),
                Err(error) => mutation_failure(op_id, error),
            }
        });
    }

    pub(super) fn load_history(
        &mut self,
        generation: crate::model::Ticket,
        ticket: crate::model::Ticket,
        thread: ThreadId,
        anchor: EntryAnchor,
    ) {
        let watched = self.watched == Some(thread) && self.watch_generation == generation;
        let client = self.client.clone();
        self.spawn_outcome(async move {
            let result = if watched {
                client
                    .list_entries(&ListEntries {
                        thread,
                        anchor,
                        limit: None,
                    })
                    .await
                    .map(Some)
            } else {
                Ok(None)
            };
            let (page, error) = match result {
                Ok(page) => (page, None),
                Err(error) => (None, Some(error)),
            };
            (
                Some(ServerMsg::HistoryLoaded {
                    generation,
                    ticket,
                    thread,
                    anchor,
                    page,
                }),
                error.map_or(Ok(()), Err),
            )
        });
    }

    pub(super) fn load_checkouts(&mut self, project: String, ticket: crate::model::Ticket) {
        let client = self.client.clone();
        let environment = self.environment.to_string();
        self.spawn_msg(async move {
            let result = async {
                let mut branches = Vec::new();
                let mut offset = None;
                loop {
                    let page = client
                        .request(&ListBranches {
                            project: project.clone(),
                            query: None,
                            offset,
                            limit: None,
                        })
                        .await?;
                    branches.extend(page.branches);
                    offset = page.next;
                    if offset.is_none() {
                        break;
                    }
                }
                let worktrees = client
                    .request(&ListWorktrees {
                        project: project.clone(),
                    })
                    .await?;
                Ok::<_, Error>(Checkouts {
                    branches,
                    worktrees: worktrees.worktrees,
                })
            }
            .await
            .map_err(|error| error.to_string());
            ServerMsg::CheckoutsLoaded {
                ticket,
                environment,
                project,
                result,
            }
        });
    }

    pub(super) fn harness_options(
        &mut self,
        ticket: crate::model::Ticket,
        harness: String,
        model: String,
    ) {
        let client = self.client.clone();
        let environment = self.environment.to_string();
        self.spawn_msg(async move {
            let result = client
                .harness_options(&HarnessOptions {
                    harness: harness.clone(),
                    model: model.clone(),
                })
                .await
                .map(|reply| reply.options)
                .map_err(|error| error.to_string());
            ServerMsg::HarnessOptionsLoaded {
                ticket,
                environment,
                harness,
                model,
                result,
            }
        });
    }

    /// Runs a transcript full-text search for the command palette.
    pub(super) fn search_threads(&mut self, request: crate::model::Ticket, query: String) {
        let client = self.client.clone();
        self.spawn_msg(async move {
            let result = client
                .search_threads(&SearchThreads {
                    query,
                    limit: Some(24),
                })
                .await
                .map_err(|error| error.to_string());
            ServerMsg::ThreadSearchResult { request, result }
        });
    }

    pub(super) fn answer(&mut self, answer: viz_client::protocol::AnswerRequest) {
        let client = self.client.clone();
        self.spawn_outcome(async move {
            let result = client.request(&answer).await;
            let closed = matches!(result, Err(Error::Closed));
            let msg = ServerMsg::RequestAnswered {
                request: answer.request,
                result: result.map(drop).map_err(|error| error.to_string()),
            };
            (Some(msg), if closed { Err(Error::Closed) } else { Ok(()) })
        });
    }

    pub(super) async fn refresh_list(&mut self) -> Result<()> {
        let list_tasks = ListTasks::default();
        let (thread_list, project_list, draft_list, task_list) = tokio::try_join!(
            self.client.list_threads_snapshot(),
            self.client.list_projects_snapshot(),
            self.client.request(&viz_client::protocol::ListDrafts {}),
            self.client.request(&list_tasks),
        )?;
        let rev = thread_list
            .rev
            .min(project_list.rev)
            .min(draft_list.rev)
            .min(task_list.rev);
        self.workspace_rev = rev;
        let mut projects = project_list.projects;
        projects.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.path.cmp(&b.path)));
        self.dispatch(ServerMsg::WorkspaceSynced {
            environment: self.environment.to_string(),
            rev,
            projects,
            drafts: draft_list.drafts,
            threads: thread_list.threads,
            tasks: task_list.tasks,
        });
        Ok(())
    }
}

fn mutation_failure(
    op_id: Option<crate::model::Ticket>,
    error: Error,
) -> (Option<ServerMsg>, Result<()>) {
    let Some(op_id) = op_id else {
        return (None, Err(error));
    };
    let detail = error.to_string();
    let closed = matches!(error, Error::Closed);
    (
        Some(ServerMsg::MutationFailed {
            op_id,
            title: "Request failed".into(),
            detail,
        }),
        if closed { Err(error) } else { Ok(()) },
    )
}

pub(super) async fn stage_into_prompt(
    content: &ContentClient,
    attachments: &[DraftAttachment],
    prompt: &mut Prompt,
) -> Result<()> {
    for file in attachments {
        let local_id = file.id.to_string();
        let mut matching = prompt.refs.iter_mut().filter_map(|target| match target {
            PromptRef::Attachment { id, .. } if *id == local_id => Some(id),
            _ => None,
        });
        if let Some(first) = matching.next() {
            let info = content
                .stage_blob(&file.name, &file.mime, &file.bytes)
                .await?;
            first.clone_from(&info.id);
            for id in matching {
                id.clone_from(&info.id);
            }
        }
    }
    Ok(())
}
