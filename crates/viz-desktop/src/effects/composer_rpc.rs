//! Asynchronous composer RPC helpers for ranked file search and queued inputs.

use viz_client::protocol::{
    Patch, RemoveQueuedInput, RunId, SearchFiles, SteerQueuedInput, ThreadId, UpdateQueuedInput,
};

use super::server::Session;
use crate::update::ServerMsg;

impl Session<'_> {
    /// Searches a checkout or registered project for files and directories,
    /// returning ranked [`viz_client::protocol::FileSearchMatch`] entries.
    pub(super) fn search_files(
        &mut self,
        root: viz_client::protocol::FileRoot,
        request: crate::model::Ticket,
        query: String,
    ) {
        let client = self.client.clone();
        self.spawn_msg(async move {
            let result = client
                .request(&SearchFiles {
                    root,
                    query,
                    limit: Some(40),
                })
                .await
                .map_err(|error| error.to_string());
            ServerMsg::FileSearchResult {
                request,
                result: result.map(|reply| reply.files),
            }
        });
    }

    /// Promotes a queued input to steer immediately.
    pub(super) fn steer_queued(&mut self, thread: ThreadId, run: RunId) {
        let client = self.client.clone();
        self.spawn_done(async move {
            client
                .request(&SteerQueuedInput { thread, run })
                .await
                .map(drop)
        });
    }

    /// Replaces a queued input in place.
    pub(super) fn update_queued(
        &mut self,
        thread: ThreadId,
        run: RunId,
        mut prompt: viz_client::protocol::Prompt,
        recovery: Box<super::DraftRecovery>,
    ) {
        let client = self.client.clone();
        let content = self.content.clone();
        self.spawn_outcome(async move {
            let outcome = async {
                super::requests::stage_into_prompt(
                    &content,
                    &recovery.draft.attachments,
                    &mut prompt,
                )
                .await?;
                client
                    .request(&UpdateQueuedInput {
                        thread,
                        run,
                        prompt: Some(prompt),
                        before: Patch::Keep,
                    })
                    .await
            }
            .await;
            if let Err(error) = outcome {
                let closed = matches!(error, viz_client::Error::Closed);
                let msg = ServerMsg::QueuedEditFailed {
                    run,
                    recovery,
                    detail: error.to_string(),
                };
                return (Some(msg), if closed { Err(error) } else { Ok(()) });
            }
            (None, Ok(()))
        });
    }

    /// Removes a queued input from the queue.
    pub(super) fn remove_queued(&mut self, thread: ThreadId, run: RunId) {
        let client = self.client.clone();
        self.spawn_done(async move {
            client
                .request(&RemoveQueuedInput { thread, run })
                .await
                .map(drop)
        });
    }
}
