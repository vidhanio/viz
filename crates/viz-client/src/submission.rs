//! Submitting a prompt at most once, whatever happens to the connection that
//! carries it.

use viz_protocol::{
    CreateProject, IdempotencyKey, LaunchIdentity, LaunchThread, Launched, SendInput, Sent,
    ThreadId, rpc::ErrorCode,
};

use crate::{
    Client, Error,
    draft::{DraftAttachment, upload_prompt_attachments},
};

/// Which composer target initiated an asynchronous attachment read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachmentTarget {
    /// Unsent local draft thread.
    Draft(viz_protocol::DraftId),
    /// Existing server thread.
    Thread(ThreadId),
}

/// A prompt on its way to the server.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Submission {
    /// Launches a thread; `register` first registers its
    /// `placement.project`, for a directory not yet a project.
    Launch {
        launch: Box<LaunchThread>,
        register: bool,
    },
    Send(SendInput),
}

/// How a [`Submission`] ended.
#[derive(Debug)]
pub enum SubmissionOutcome {
    /// The thread launched.
    Created(Launched),
    /// The input was accepted.
    Sent(Sent),
    /// The server refused the request; resubmitting it unchanged would fail
    /// again.
    Rejected(Error),
    /// The server may or may not have run it; resubmit under the same key.
    Unknown,
}

impl Submission {
    /// Uploads `attachments`, then submits once under `id`.
    pub async fn submit(
        self,
        client: &Client,
        id: IdempotencyKey,
        attachments: &[DraftAttachment],
    ) -> SubmissionOutcome {
        let result = match self {
            Self::Launch {
                mut launch,
                register,
            } => {
                async {
                    if register && let Some(path) = launch.placement.project.take() {
                        let project = client.request(&CreateProject { path, name: None }).await?;
                        launch.placement.project = Some(project.project.path);
                    }
                    launch.identity = LaunchIdentity::keyed(id);
                    if let Some(prompt) = &launch.prompt {
                        upload_prompt_attachments(client, attachments, prompt).await?;
                    }
                    Ok(SubmissionOutcome::Created(
                        client.request(launch.as_ref()).await?,
                    ))
                }
                .await
            }
            Self::Send(mut input) => {
                async {
                    input.request_id = Some(id);
                    if let Some(prompt) = &input.prompt {
                        upload_prompt_attachments(client, attachments, prompt).await?;
                    }
                    Ok(SubmissionOutcome::Sent(client.request(&input).await?))
                }
                .await
            }
        };
        result.unwrap_or_else(|error: Error| match error {
            Error::Rpc {
                code:
                    ErrorCode::INVALID_PARAMS
                    | ErrorCode::NOT_FOUND
                    | ErrorCode::UNAUTHORIZED
                    | ErrorCode::METHOD_NOT_FOUND,
                ..
            } => SubmissionOutcome::Rejected(error),
            Error::Closed(_) => SubmissionOutcome::Unknown,
            Error::Connect { .. }
            | Error::Ssh { .. }
            | Error::Rpc { .. }
            | Error::Encode { .. }
            | Error::Decode { .. }
            | Error::WriteContent(_)
            | Error::Environment { .. }
            | Error::Protocol { .. } => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "submission outcome unknown"
                );
                SubmissionOutcome::Unknown
            }
        })
    }
}
