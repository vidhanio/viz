//! Asynchronous RPC request helpers dispatched by [`super::server::Session`].

use viz_client::{
    ContentClient, Error, Result,
    protocol::{
        EntryAnchor, HarnessOptions, ListBranches, ListEntries, ListHarnesses, ListWorktrees,
        Patch, ProjectSettingsPatch, Prompt, PromptRef, RetitleThread, SearchThreads, ThreadId,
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
            let result = client
                .request(&ListHarnesses {})
                .await
                .map(|reply| reply.harnesses);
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
                            .request(params.as_ref())
                            .await
                            .map(|reply| SubmissionOutcome::Created(reply.thread))
                    }
                    Submission::Send(mut input) => {
                        input.request_id = Some(key.id.clone());
                        stage_into_prompt(&content, &attachments, &mut input.prompt).await?;
                        client
                            .request(&input)
                            .await
                            .map(|_| SubmissionOutcome::Sent)
                    }
                }
            }
            .await;
            let (outcome, connection) = match result {
                Ok(outcome) => (outcome, Ok(())),
                Err(Error::Closed) => (SubmissionOutcome::Unknown, Err(Error::Closed)),
                Err(
                    error @ Error::Rpc {
                        code:
                            viz_client::protocol::rpc::ErrorCode::INVALID_PARAMS
                            | viz_client::protocol::rpc::ErrorCode::NOT_FOUND
                            | viz_client::protocol::rpc::ErrorCode::UNAUTHORIZED
                            | viz_client::protocol::rpc::ErrorCode::METHOD_NOT_FOUND,
                        ..
                    },
                ) => (SubmissionOutcome::Rejected(error.to_string()), Ok(())),
                Err(error) => {
                    tracing::warn!(%error, "submission outcome unknown");
                    (SubmissionOutcome::Unknown, Ok(()))
                }
            };
            (
                Some(ServerMsg::SubmissionFinished { key, outcome }),
                connection,
            )
        });
    }

    pub(super) fn triage(
        &mut self,
        thread: ThreadId,
        action: viz_client::protocol::TriageAction,
        undo_title: Option<&'static str>,
    ) {
        let client = self.client.clone();
        self.spawn_outcome(async move {
            let settled = matches!(action, viz_client::protocol::TriageAction::Settle);
            match client.request(&TriageThread { thread, action }).await {
                Ok(reply) => (
                    Some(ServerMsg::Triaged {
                        thread,
                        settled,
                        undo_title,
                        prior: reply.prior,
                    }),
                    Ok(()),
                ),
                Err(error) => mutation_failure(None, error),
            }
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
                    match client.request_revisioned(&request).await {
                        Ok(reply) => (
                            op_id.map(|op_id| ServerMsg::MutationOk {
                                op_id,
                                rev: reply.rev,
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
                    match client.request_revisioned(&params).await {
                        Ok(reply) => (
                            op_id.map(|op_id| ServerMsg::MutationOk {
                                op_id,
                                rev: reply.rev,
                            }),
                            Ok(()),
                        ),
                        Err(error) => mutation_failure(op_id, error),
                    }
                }
                ThreadChange::Project(project) => {
                    let params = UpdateThread {
                        thread,
                        title: None,
                        project: project.map_or(Patch::Clear, Patch::Set),
                    };
                    match client.request_revisioned(&params).await {
                        Ok(reply) => (
                            op_id.map(|op_id| ServerMsg::MutationOk {
                                op_id,
                                rev: reply.rev,
                            }),
                            Ok(()),
                        ),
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
                        .request_revisioned(&UpdateProject {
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
                Ok(reply) => (
                    op_id.map(|op_id| ServerMsg::MutationOk {
                        op_id,
                        rev: reply.rev,
                    }),
                    Ok(()),
                ),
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
                    .request(&ListEntries {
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
            let outcome = match error {
                Some(error) if matches!(error, viz_client::Error::Closed) => Err(error),
                _ => Ok(()),
            };
            (
                Some(ServerMsg::HistoryLoaded {
                    generation,
                    ticket,
                    thread,
                    anchor,
                    page,
                }),
                outcome,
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
                .request(&HarnessOptions {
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
                .request(&SearchThreads {
                    query,
                    limit: Some(24),
                })
                .await
                .map_err(|error| error.to_string());
            ServerMsg::ThreadSearchResult {
                request,
                result: result.map(|reply| reply.hits),
            }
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
        if let Some(change) = self.driver.watch_workspace().await? {
            self.on_change(change);
        }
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
            let blob = info.reference.blob.to_string();
            first.clone_from(&blob);
            for id in matching {
                id.clone_from(&blob);
            }
        }
    }
    Ok(())
}
