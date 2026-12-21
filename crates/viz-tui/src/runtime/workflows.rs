//! Async runtime jobs for W5.4 workflows: search coalescing, usage refresh,
//! metadata/delete/fork/launch mutations, Git listings, and history paging.

use anyhow::Result;
use ratatui::backend::Backend;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{GitTarget, Patch, methods},
};

use super::{Runtime, jobs::Done};
use crate::{LaunchOrigin, Msg, dialog::SearchHitRow, effect::MetadataChange};

/// One coalesced full-text search request.
#[derive(Debug, Clone)]
pub(super) struct SearchRequest {
    request_id: u64,
    query: String,
    envs: Vec<EnvId>,
}

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn search(&mut self, request_id: u64, query: String, envs: Vec<EnvId>) {
        self.search_pending = Some(SearchRequest {
            request_id,
            query,
            envs,
        });
        self.pump_search();
    }

    fn pump_search(&mut self) {
        if self.search_inflight.is_some() {
            return;
        }
        let Some(request) = self.search_pending.take() else {
            return;
        };
        self.search_inflight = Some(request.request_id);
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let mut rows = Vec::new();
            let mut first_error: Option<String> = None;
            for env in &request.envs {
                let result = fleet
                    .call(
                        env,
                        methods::Search {
                            query: request.query.clone(),
                            thread_id: None,
                            limit: Some(50),
                        },
                    )
                    .await;
                match result {
                    Ok(hits) => rows.extend(
                        hits.into_iter()
                            .map(|hit| SearchHitRow::from_hit(env.clone(), hit)),
                    ),
                    Err(error) => {
                        first_error.get_or_insert_with(|| format!("@{env}: {error}"));
                    }
                }
            }
            let result = match (first_error, rows) {
                (Some(error), rows) if rows.is_empty() => Err(error),
                (_, rows) => Ok(rows),
            };
            Done::SearchResults {
                request_id: request.request_id,
                result,
            }
        });
    }

    pub(super) fn complete_search(
        &mut self,
        request_id: u64,
        result: Result<Vec<SearchHitRow>, String>,
    ) -> Result<()> {
        self.search_inflight = None;
        self.pump_search();
        let _quit = self.dispatch(Msg::SearchResults { request_id, result })?;
        Ok(())
    }

    pub(super) fn refresh_usage(&mut self, envs: Vec<EnvId>) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let mut first_error: Option<String> = None;
            for env in &envs {
                if let Err(error) = fleet.refresh_subscriptions(env).await
                    && first_error.is_none()
                {
                    first_error = Some(format!("@{env}: {error}"));
                }
            }
            Done::UsageRefreshed {
                result: first_error.map_or(Ok(()), Err),
            }
        });
    }

    pub(super) fn update_metadata(&mut self, key: ThreadKey, change: MetadataChange) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let (title, archived, unread) = match &change {
                MetadataChange::Rename { title } => (Some(title.clone()), None, None),
                MetadataChange::Archive => (None, Some(true), None),
                MetadataChange::Unarchive => (None, Some(false), None),
                MetadataChange::SetUnread(unread) => (None, None, Some(*unread)),
                MetadataChange::AutoRead => (None, None, Some(false)),
            };
            let request = methods::ThreadUpdate {
                id: key.id.clone(),
                title,
                archived,
                unread,
                harness: Patch::Unchanged,
                settings: None,
            };
            let result = fleet
                .call(&key.env, request)
                .await
                .map(|detail| detail.summary)
                .map_err(|error| error.to_string());
            Done::MetadataUpdated {
                key,
                change,
                result,
            }
        });
    }

    pub(super) fn delete_thread(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let result = fleet
                .call(&key.env, methods::ThreadDelete { id: key.id.clone() })
                .await
                .map_err(|error| error.to_string());
            Done::ThreadDeleted { key, result }
        });
    }

    pub(super) fn fork_thread(
        &mut self,
        source: ThreadKey,
        title: Option<String>,
        worktree_branch: Option<String>,
    ) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let env = source.env.clone();
            let request = methods::ThreadFork {
                id: source.id,
                up_to_seq: None,
                title,
                worktree_branch,
            };
            let result = fleet
                .call(&env, request)
                .await
                .map(|detail| ThreadKey::new(env.clone(), detail.summary.id))
                .map_err(|error| error.to_string());
            Done::Forked { result }
        });
    }

    pub(super) fn launch_thread_in(
        &mut self,
        env: EnvId,
        cwd: String,
        worktree_branch: Option<String>,
        title: Option<String>,
    ) {
        let state = self.fleet.state();
        let fallback = self
            .app
            .active()
            .and_then(|key| state.summary(key))
            .and_then(|summary| summary.harness.clone());
        let (harness, settings) = self.app.launch_settings(&env, fallback);
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let request = methods::ThreadLaunch {
                cwd,
                parent: None,
                thread_id: None,
                turn_id: None,
                title,
                worktree_branch,
                harness,
                settings,
                prompt: None,
                attachments: Vec::new(),
            };
            let key = fleet
                .call(&env, request)
                .await
                .map(|detail| ThreadKey::new(env.clone(), detail.summary.id))
                .map_err(|error| error.to_string());
            Done::Launched {
                env,
                origin: LaunchOrigin::NewThread,
                key,
                revision: None,
            }
        });
    }

    pub(super) fn clear_draft(&mut self, key: &ThreadKey) {
        if self.drafts.clear(key) {
            self.persist();
        }
    }

    pub(super) fn load_worktrees(&mut self, request_id: u64, env: EnvId, path: String) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let result = fleet
                .call(
                    &env,
                    methods::GitWorktrees {
                        target: GitTarget::Path { path },
                    },
                )
                .await
                .map_err(|error| error.to_string());
            Done::WorktreesLoaded { request_id, result }
        });
    }

    pub(super) fn load_branches(&mut self, request_id: u64, env: EnvId, path: String) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let result = fleet
                .call(
                    &env,
                    methods::GitBranches {
                        target: GitTarget::Path { path },
                    },
                )
                .await
                .map_err(|error| error.to_string());
            Done::BranchesLoaded { request_id, result }
        });
    }

    pub(super) fn load_history(&mut self, key: ThreadKey, entry_seq: i64) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            for _page in 0..64 {
                let state = fleet.state();
                let Some(view) = state.thread(&key) else {
                    return Done::Notice(format!("load history: thread {} is not open", key.id));
                };
                let reached = view.entries().iter().any(|entry| entry.seq == entry_seq)
                    || view
                        .entries()
                        .first()
                        .is_some_and(|first| first.seq <= entry_seq)
                    || !view.has_more_older();
                if reached {
                    return Done::Updated;
                }
                if let Err(error) = fleet.load_older(&key).await {
                    return Done::Notice(format!("load history: {error}"));
                }
            }
            Done::Updated
        });
    }
}
