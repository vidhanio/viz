//! Asynchronous RPC request helpers dispatched by [`super::server::Session`].

use std::io;

use sha2::{Digest, Sha256};
use viz_client::{
    ContentClient, Error, ProjectIconFetch, Result,
    protocol::{
        EntryAnchor, HarnessOptions, LaunchThread, ListBranches, ListEntries, ListTasks,
        ListWorktrees, Patch, ProjectSettingsPatch, Prompt, PromptRef, RetitleThread,
        SearchThreads, SendInput, ThreadId, TriageThread, UpdateProject, UpdateThread,
    },
};

use super::{ProjectChange, ThreadChange, server::Session};
use crate::{
    model::{Checkouts, DraftAttachment},
    update::ServerMsg,
};

impl Session<'_> {
    /// Relists harnesses so the model picker's catalog stays current.
    pub(super) fn refresh_harnesses(&mut self) {
        let client = self.client.clone();
        self.spawn_outcome(async move {
            match client.list_harnesses().await {
                Ok(harnesses) => (Some(ServerMsg::HarnessesSynced(harnesses)), Ok(())),
                Err(error) => (None, Err(error)),
            }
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

    pub(super) fn launch(
        &mut self,
        draft: viz_client::protocol::DraftId,
        mut params: LaunchThread,
        mut recovery: Box<crate::model::DraftData>,
    ) {
        let client = self.client.clone();
        let content = self.content.clone();
        let environment = std::sync::Arc::clone(&self.environment);
        self.spawn_outcome(async move {
            let outcome = async {
                if let Some(prompt) = &mut params.prompt {
                    stage_into_prompt(&content, &recovery.attachments, prompt).await?;
                }
                let fingerprint = submission_fingerprint(&environment, &params);
                params.request_id = Some(submission_id(&mut recovery, fingerprint));
                client.launch_thread(&params).await
            }
            .await;
            match outcome {
                Ok(thread) => (Some(ServerMsg::ThreadCreated { draft, thread }), Ok(())),
                Err(error) => {
                    let detail = error.to_string();
                    let closed = matches!(error, Error::Closed);
                    if !closed {
                        recovery.retry_submission = None;
                    }
                    let msg = ServerMsg::LaunchFailed {
                        draft,
                        recovery,
                        title: "Request failed".into(),
                        detail: Some(detail),
                    };
                    (Some(msg), if closed { Err(error) } else { Ok(()) })
                }
            }
        });
    }

    pub(super) fn send_input(
        &mut self,
        mut input: SendInput,
        mut recovery: Option<Box<super::DraftRecovery>>,
    ) {
        let client = self.client.clone();
        let content = self.content.clone();
        let environment = std::sync::Arc::clone(&self.environment);
        self.spawn_outcome(async move {
            let outcome = async {
                if let Some(recovery) = &mut recovery {
                    stage_into_prompt(&content, &recovery.draft.attachments, &mut input.prompt)
                        .await?;
                    let mode = input.mode.take();
                    let fingerprint = submission_fingerprint(&environment, &input);
                    input.mode = mode;
                    input.request_id = Some(submission_id(&mut recovery.draft, fingerprint));
                }
                client.send(&input).await
            }
            .await;
            match outcome {
                Ok(_) => (None, Ok(())),
                Err(error) => {
                    let detail = error.to_string();
                    let closed = matches!(error, Error::Closed);
                    if !closed && let Some(recovery) = &mut recovery {
                        recovery.draft.retry_submission = None;
                    }
                    let msg = ServerMsg::SendFailed {
                        thread: input.thread,
                        recovery,
                        title: "Request failed".into(),
                        detail: Some(detail),
                    };
                    (Some(msg), if closed { Err(error) } else { Ok(()) })
                }
            }
        });
    }

    pub(super) fn load_draft(&mut self, draft: viz_client::protocol::DraftId) {
        let client = self.client.clone();
        self.spawn_msg(async move {
            let result = client
                .list_harnesses()
                .await
                .map_err(|error| error.to_string());
            ServerMsg::DraftHarnessesLoaded {
                draft,
                result: Some(result),
            }
        });
    }

    pub(super) fn update_thread(
        &mut self,
        op_id: Option<u64>,
        thread: ThreadId,
        change: ThreadChange,
    ) {
        let client = self.client.clone();
        self.spawn_outcome(async move {
            match change {
                ThreadChange::Triage(action) => {
                    let request = TriageThread { thread, action };
                    match client.request(&request).await {
                        Ok(triaged) => (
                            Some(ServerMsg::ThreadTriaged {
                                op_id,
                                thread,
                                lifecycle: Box::new(triaged.lifecycle),
                            }),
                            Ok(()),
                        ),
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
        self.spawn_outcome(async move {
            match client.request(&RetitleThread { thread }).await {
                Ok(updated) => (
                    Some(ServerMsg::ThreadRetitled {
                        thread,
                        title: updated.title,
                    }),
                    Ok(()),
                ),
                Err(error) => (None, Err(error)),
            }
        });
    }

    pub(super) fn read_project_icon(&mut self, project: String, etag: Option<String>) {
        let content = self.content.clone();
        let environment = self.environment.to_string();
        self.spawn_opt_msg(async move {
            let Ok(reply) = content
                .get_project_icon(&project, etag.as_deref(), 1024 * 1024)
                .await
            else {
                return None;
            };
            let payload = match reply {
                ProjectIconFetch::None => Some((None, None)),
                ProjectIconFetch::Unchanged { .. } => None,
                ProjectIconFetch::Image { etag, mime, bytes } => {
                    Some((Some(etag), Some((mime, bytes))))
                }
            };
            payload.map(|(etag, image)| ServerMsg::ProjectIconLoaded {
                environment,
                project,
                etag,
                image,
            })
        });
    }

    pub(super) fn project(&mut self, op_id: Option<u64>, change: ProjectChange) {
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

    pub(super) fn load_history(&mut self, thread: ThreadId, anchor: EntryAnchor) {
        let watched = self.watched == Some(thread);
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
                    thread,
                    anchor,
                    page,
                }),
                error.map_or(Ok(()), Err),
            )
        });
    }

    pub(super) fn load_checkouts(&mut self, project: String) {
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
                environment,
                project,
                result,
            }
        });
    }

    pub(super) fn harness_options(&mut self, harness: String, model: String) {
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
                environment,
                harness,
                model,
                result,
            }
        });
    }

    /// Runs a transcript full-text search for the command palette.
    pub(super) fn search_threads(&mut self, request: u64, query: String) {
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

fn mutation_failure(op_id: Option<u64>, error: Error) -> (Option<ServerMsg>, Result<()>) {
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

/// Writes serialized parameters straight into a digest so large attachments
/// need no additional JSON allocation for retry identity.
struct SubmissionHash(Sha256);

impl io::Write for SubmissionHash {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn submission_fingerprint(environment: &str, payload: &impl serde::Serialize) -> Option<[u8; 32]> {
    let mut writer = SubmissionHash(Sha256::new());
    serde_json::to_writer(&mut writer, &(environment, payload)).ok()?;
    Some(writer.0.finalize().into())
}

fn submission_id(
    draft: &mut crate::model::DraftData,
    fingerprint: Option<[u8; 32]>,
) -> viz_client::protocol::IdempotencyKey {
    let id = draft
        .retry_submission
        .take()
        .filter(|(_, previous)| Some(*previous) == fingerprint)
        .map_or_else(|| uuid::Uuid::new_v4().into(), |(id, _)| id);
    draft.retry_submission = fingerprint.map(|fingerprint| (id.clone(), fingerprint));
    id
}
