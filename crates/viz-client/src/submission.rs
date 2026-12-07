//! Submitting a prompt at most once, whatever happens to the connection that
//! carries it.
//!
//! Every launch or send carries an idempotency key. When its outcome is
//! [`SubmissionOutcome::Unknown`] (the connection dropped, or the reply was
//! lost), the client puts the prompt back where the user can resubmit it, and
//! [`submission_id`] reuses the earlier key for an unchanged resubmission, so
//! the server runs it once.

use std::io;

use sha2::{Digest, Sha256};
use viz_protocol::{
    CreateProject, IdempotencyKey, LaunchThread, Launched, SendInput, Sent, ThreadId,
    rpc::ErrorCode,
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubmissionKey {
    pub environment: String,
    pub target: AttachmentTarget,
    pub id: IdempotencyKey,
}

/// A prompt on its way to the server.
#[derive(Debug)]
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
    Rejected(String),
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
                    launch.request_id = Some(id);
                    if let Some(prompt) = &mut launch.prompt {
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
                    if let Some(prompt) = &mut input.prompt {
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
            } => SubmissionOutcome::Rejected(crate::report(&error)),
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

/// The idempotency key for a request with `fingerprint`: the key of the
/// attempt recorded in `retry` when it was the same request, else a new one.
/// Records the attempt in `retry`.
pub fn submission_id(
    retry: &mut Option<(IdempotencyKey, [u8; 32])>,
    fingerprint: [u8; 32],
) -> IdempotencyKey {
    let id = retry
        .as_ref()
        .filter(|(_, previous)| *previous == fingerprint)
        .map_or_else(IdempotencyKey::generate, |(id, _)| id.clone());
    *retry = Some((id.clone(), fingerprint));
    id
}

/// Hash the local wire parameters before staging attachments, while their
/// reference IDs are still those of the editor snapshot.
///
/// # Panics
///
/// Panics if the provided parameters cannot be serialized to JSON.
#[must_use]
pub fn fingerprint(environment: &str, params: &impl serde::Serialize) -> [u8; 32] {
    let mut hash = SubmissionHash(Sha256::new());
    serde_json::to_writer(&mut hash, &(environment, params))
        .expect("submission parameters serialize to JSON");
    hash.0.finalize().into()
}

struct SubmissionHash(Sha256);

impl io::Write for SubmissionHash {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
