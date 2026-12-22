//! Async runtime jobs for W5.4 workflows: search coalescing, usage refresh,
//! metadata/delete/fork/launch mutations, Git listings, and history paging.

use anyhow::Result;
use ratatui::backend::Backend;
use viz_app::{
    EnvId, FleetState, ThreadKey,
    protocol::{EntryId, GitTarget, Patch, methods},
};

use super::{JobGuard, Runtime, jobs::Done};
use crate::{LaunchOrigin, Msg, dialog::SearchHitRow, effect::MetadataChange, msg::HistoryOutcome};

const MAX_HISTORY_PAGES: usize = 64;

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

    pub(super) fn pump_search(&mut self) {
        if self.search_inflight.is_some() {
            return;
        }
        let Some(SearchRequest {
            request_id,
            query,
            envs,
        }) = self.search_pending.take()
        else {
            return;
        };
        self.search_inflight = Some(request_id);
        let fleet = self.fleet.clone();
        self.spawn_job(Some(JobGuard::Search(request_id)), async move {
            let results = futures_util::future::join_all(envs.into_iter().map(|env| {
                let fleet = fleet.clone();
                let query = query.clone();
                async move {
                    let result = fleet
                        .call(
                            &env,
                            methods::Search {
                                query,
                                thread_id: None,
                                limit: Some(50),
                            },
                        )
                        .await;
                    (env, result)
                }
            }))
            .await;
            let mut rows = Vec::new();
            let mut errors = Vec::new();
            for (env, result) in results {
                match result {
                    Ok(hits) => rows.extend(
                        hits.into_iter()
                            .map(|hit| SearchHitRow::from_hit(env.clone(), hit)),
                    ),
                    Err(error) => errors.push(format!("@{env}: {error}")),
                }
            }
            let warning = if errors.is_empty() {
                None
            } else {
                Some(errors.join("; "))
            };
            let result = match &warning {
                Some(error) if rows.is_empty() => Err(error.clone()),
                _ => Ok(rows),
            };
            Done::SearchResults {
                request_id,
                result,
                warning,
            }
        });
    }

    pub(super) fn complete_search(
        &mut self,
        request_id: u64,
        result: Result<Vec<SearchHitRow>, String>,
        warning: Option<String>,
    ) -> Result<()> {
        self.search_inflight = None;
        self.pump_search();
        let _quit = self.dispatch(Msg::SearchResults {
            request_id,
            result,
            warning,
        })?;
        Ok(())
    }

    pub(super) fn refresh_usage(&mut self, request_id: u64, envs: Vec<EnvId>) {
        let fleet = self.fleet.clone();
        self.spawn_job(Some(JobGuard::Usage(request_id)), async move {
            let results = futures_util::future::join_all(envs.into_iter().map(|env| {
                let fleet = fleet.clone();
                async move {
                    let result = fleet.refresh_subscriptions(&env).await;
                    (env, result)
                }
            }))
            .await;
            let errors = results
                .into_iter()
                .filter_map(|(env, result)| result.err().map(|error| format!("@{env}: {error}")))
                .collect::<Vec<_>>();
            let result = if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            };
            Done::Msg(Msg::UsageRefreshed { request_id, result })
        });
    }

    pub(super) fn update_metadata(&mut self, key: ThreadKey, change: MetadataChange) {
        let fleet = self.fleet.clone();
        let guard = JobGuard::Metadata {
            key: key.clone(),
            change: change.clone(),
        };
        self.spawn_job(Some(guard), async move {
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
            Done::Msg(Msg::MetadataUpdated {
                key,
                change,
                result,
            })
        });
    }

    pub(super) fn delete_thread(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.spawn_job(None, async move {
            let result = fleet
                .call(&key.env, methods::ThreadDelete { id: key.id.clone() })
                .await
                .map_err(|error| error.to_string());
            Done::Msg(Msg::ThreadDeleted { key, result })
        });
    }

    pub(super) fn fork_thread(
        &mut self,
        source: ThreadKey,
        title: Option<String>,
        worktree_branch: Option<String>,
    ) {
        let fleet = self.fleet.clone();
        self.spawn_job(None, async move {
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
            Done::Msg(Msg::Forked { result })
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
        self.spawn_job(
            Some(JobGuard::Launch {
                env: env.clone(),
                origin: LaunchOrigin::NewThread,
            }),
            async move {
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
            },
        );
    }

    pub(super) fn clear_draft(&mut self, key: &ThreadKey) {
        if self.drafts.clear(key) {
            self.persist_now();
        }
    }

    pub(super) fn load_worktrees(&mut self, request_id: u64, env: EnvId, path: String) {
        let fleet = self.fleet.clone();
        self.spawn_job(Some(JobGuard::Worktrees(request_id)), async move {
            let result = fleet
                .call(
                    &env,
                    methods::GitWorktrees {
                        target: GitTarget::Path { path },
                    },
                )
                .await
                .map_err(|error| error.to_string());
            Done::Msg(Msg::WorktreesLoaded { request_id, result })
        });
    }

    pub(super) fn load_branches(&mut self, request_id: u64, env: EnvId, path: String) {
        let fleet = self.fleet.clone();
        self.spawn_job(Some(JobGuard::Branches(request_id)), async move {
            let result = fleet
                .call(
                    &env,
                    methods::GitBranches {
                        target: GitTarget::Path { path },
                    },
                )
                .await
                .map_err(|error| error.to_string());
            Done::Msg(Msg::BranchesLoaded { request_id, result })
        });
    }

    #[expect(
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "history paging waits for both the client page and merged fleet publication"
    )]
    pub(super) fn load_history(&mut self, key: ThreadKey, target: EntryId, entry_seq: i64) {
        let fleet = self.fleet.clone();
        let guard = JobGuard::History {
            key: key.clone(),
            target: target.clone(),
        };
        self.spawn_job(Some(guard), async move {
            let mut state_rx = fleet.subscribe();
            let client = fleet.client(&key.env);
            let mut previous_first = None;
            let mut pages = 0_usize;
            let outcome = loop {
                let state = fleet.state();
                let Some(view) = state.thread(&key) else {
                    break Err(format!("thread {} is not open", key.id));
                };
                if view
                    .entries()
                    .iter()
                    .any(|entry| entry.id == target || entry.seq == entry_seq)
                {
                    break Ok(HistoryOutcome::Found);
                }
                let first_seq = view.entries().first().map(|entry| entry.seq);
                let has_more = view.has_more_older();
                if !has_more || first_seq.is_some_and(|seq| seq <= entry_seq) {
                    break Ok(HistoryOutcome::Exhausted);
                }
                if previous_first.is_some_and(|previous| first_seq == Some(previous)) {
                    break Ok(HistoryOutcome::Exhausted);
                }
                if pages >= MAX_HISTORY_PAGES {
                    break Ok(HistoryOutcome::PageLimit);
                }
                previous_first = first_seq;
                let client_before = client.as_ref().and_then(|client| {
                    let state = client.snapshot();
                    let view = state.workspace.thread(&key.id)?;
                    Some((
                        view.entries().first().map(|entry| entry.seq),
                        view.has_more_older(),
                        view.entries()
                            .iter()
                            .any(|entry| entry.id == target || entry.seq == entry_seq),
                    ))
                });
                let loaded = fleet.load_older(&key).await;
                let client_changed = client.as_ref().is_some_and(|client| {
                    let state = client.snapshot();
                    let Some(view) = state.workspace.thread(&key.id) else {
                        return true;
                    };
                    client_before.is_none_or(|(first, more, found)| {
                        view.entries().first().map(|entry| entry.seq) != first
                            || view.has_more_older() != more
                            || found
                            || view
                                .entries()
                                .iter()
                                .any(|entry| entry.id == target || entry.seq == entry_seq)
                    })
                });
                if client_changed {
                    let _refreshed = wait_for_fleet_page(
                        &mut state_rx,
                        &key,
                        first_seq,
                        has_more,
                        &target,
                        entry_seq,
                    )
                    .await;
                }
                match loaded {
                    Ok(_has_more) => pages = pages.saturating_add(1),
                    Err(error) => break Err(error.to_string()),
                }
            };
            Done::Msg(Msg::HistoryLoaded {
                key,
                target,
                outcome,
            })
        });
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "page-change predicate carries previous page cursor and target identity"
)]
async fn wait_for_fleet_page(
    state_rx: &mut tokio::sync::watch::Receiver<std::sync::Arc<FleetState>>,
    key: &ThreadKey,
    previous_first: Option<i64>,
    previous_has_more: bool,
    target: &EntryId,
    entry_seq: i64,
) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let state = state_rx.borrow_and_update().clone();
        if let Some(view) = state.thread(key)
            && (view.entries().first().map(|entry| entry.seq) != previous_first
                || view.has_more_older() != previous_has_more
                || view
                    .entries()
                    .iter()
                    .any(|entry| entry.id == *target || entry.seq == entry_seq))
        {
            return true;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match tokio::time::timeout(remaining, state_rx.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => return false,
        }
    }
}
