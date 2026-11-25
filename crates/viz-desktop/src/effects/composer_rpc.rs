//! Asynchronous composer RPC helpers: ranked file search, GitHub `#`
//! pull-request/issue search, queued-input mutations.

use viz_client::protocol::{
    GitHubItemKind, GitHubSearch, Patch, RemoveQueuedInput, RunId, SearchFiles, SteerQueuedInput,
    ThreadId, UpdateQueuedInput,
};

use super::server::Session;
use crate::update::ServerMsg;

impl Session<'_> {
    /// Searches a checkout or registered project for files and directories,
    /// returning ranked [`viz_client::protocol::FileSearchMatch`] entries.
    pub(super) fn search_files(
        &mut self,
        root: viz_client::protocol::FileRoot,
        request: u64,
        query: String,
    ) {
        let client = self.client.clone();
        self.spawn_msg(async move {
            let result = client
                .search_files(&SearchFiles {
                    root,
                    query,
                    limit: Some(40),
                })
                .await
                .map_err(|error| error.to_string());
            ServerMsg::FileSearchResult { request, result }
        });
    }

    /// Searches GitHub pull requests and issues for a project's `#` mention
    /// drawer, placing pull requests ahead of issues.
    pub(super) fn search_github(&mut self, project: String, request: u64, query: String) {
        let client = self.client.clone();
        self.spawn_msg(async move {
            let pr_req = GitHubSearch {
                project: project.clone(),
                kind: GitHubItemKind::PullRequest,
                query: query.clone(),
                page: Some(1),
            };
            let issue_req = GitHubSearch {
                project,
                kind: GitHubItemKind::Issue,
                query,
                page: Some(1),
            };
            let (prs, issues) = tokio::join!(client.request(&pr_req), client.request(&issue_req));
            let result = match (prs, issues) {
                (Ok(mut pr_list), Ok(issue_list)) => {
                    pr_list.items.extend(issue_list.items);
                    Ok(pr_list.items)
                }
                (Ok(pr_list), Err(_)) => Ok(pr_list.items),
                (Err(_), Ok(issue_list)) => Ok(issue_list.items),
                (Err(error), Err(_)) => Err(error.to_string()),
            };
            ServerMsg::GitHubSearchResult { request, result }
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
                let msg = ServerMsg::SendFailed {
                    thread,
                    recovery: Some(recovery),
                    title: "Couldn’t update queued input".into(),
                    detail: Some(error.to_string()),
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
                .remove_queued_input(&RemoveQueuedInput { thread, run })
                .await
        });
    }
}
