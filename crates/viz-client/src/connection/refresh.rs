//! Background workspace snapshot and per-thread detail refreshes.

use viz_protocol::{ErrorCode, SubscriptionId, ThreadDetail, ThreadId, WorkspaceSnapshot, methods};

use super::{ConnectionTask, RpcEvent, WorkspaceMutation};

impl ConnectionTask {
    pub(super) fn request_workspace_refresh(&mut self) {
        if self.live.is_none() {
            return;
        }
        if self.refreshing_workspace {
            self.workspace_refresh_dirty = true;
            return;
        }
        let Some(client) = self.live.as_ref().map(|live| live.client.clone()) else {
            return;
        };
        self.refreshing_workspace = true;
        let generation = self.generation;
        let start_loaded = self.workspace.loaded_subscriptions();
        let rpc_tx = self.rpc_tx.clone();
        tokio::spawn(async move {
            let result = client.call(methods::WorkspaceSnapshot).await;
            let _sent = rpc_tx.send(RpcEvent::WorkspaceSnapshot {
                generation,
                start_loaded,
                result,
            });
        });
    }

    pub(super) fn handle_workspace_snapshot(
        &mut self,
        generation: u64,
        start_loaded: &[(ThreadId, SubscriptionId)],
        result: Result<WorkspaceSnapshot, viz_rpc::Error>,
    ) {
        if generation != self.generation {
            return;
        }
        if self.live.is_none() {
            self.refreshing_workspace = false;
            return;
        }
        self.refreshing_workspace = false;
        match result {
            Ok(snapshot) => {
                let preserve: Vec<ThreadId> = self
                    .workspace
                    .loaded_subscriptions()
                    .into_iter()
                    .filter(|(id, subscription)| {
                        !start_loaded
                            .iter()
                            .any(|(started_id, started_subscription)| {
                                started_id == id && started_subscription == subscription
                            })
                    })
                    .map(|(id, _subscription)| id)
                    .collect();
                self.workspace
                    .replace_snapshot_preserving(snapshot, &preserve);
                for mutation in std::mem::take(&mut self.workspace_refresh_buffer) {
                    match mutation {
                        WorkspaceMutation::Summary(summary) => {
                            self.workspace.upsert_summary(*summary);
                        }
                        WorkspaceMutation::Removed(id) => {
                            self.workspace.remove_thread(&id);
                        }
                        WorkspaceMutation::Harnesses(harnesses) => {
                            self.workspace.apply_harnesses(harnesses);
                        }
                        WorkspaceMutation::Subscriptions(subscriptions) => {
                            self.workspace.apply_subscriptions(subscriptions);
                        }
                    }
                }
                self.publish();
                self.spawn_thread_detail_refreshes();
                if self.workspace_refresh_dirty {
                    self.workspace_refresh_dirty = false;
                    self.request_workspace_refresh();
                }
            }
            Err(error) => {
                tracing::debug!(%error, "refreshing invalidated workspace failed");
                self.reconnecting(format!("refreshing workspace: {error}"), None);
            }
        }
    }

    fn spawn_thread_detail_refreshes(&self) {
        let Some(client) = self.live.as_ref().map(|live| live.client.clone()) else {
            return;
        };
        let generation = self.generation;
        let rpc_tx = self.rpc_tx.clone();
        let mut targets = Vec::new();
        for id in self.workspace.loaded_thread_ids() {
            if let Some(view) = self.workspace.thread(&id) {
                targets.push((id, view.subscription_id().clone(), view.thread_rev()));
            }
        }
        for (id, subscription_id, start_thread_rev) in targets {
            let client = client.clone();
            let rpc_tx = rpc_tx.clone();
            tokio::spawn(async move {
                let result = client.call(methods::ThreadGet { id: id.clone() }).await;
                let _sent = rpc_tx.send(RpcEvent::ThreadDetail {
                    generation,
                    id,
                    subscription_id,
                    start_thread_rev,
                    result: Box::new(result),
                });
            });
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "detail refresh completion carries generation, identity, revision stamp, and result"
    )]
    pub(super) fn handle_thread_detail(
        &mut self,
        generation: u64,
        id: &ThreadId,
        subscription_id: &SubscriptionId,
        start_thread_rev: u64,
        result: Box<Result<ThreadDetail, viz_rpc::Error>>,
    ) {
        if generation != self.generation {
            return;
        }
        let matches = self.workspace.thread(id).is_some_and(|view| {
            view.subscription_id() == subscription_id && view.thread_rev() == start_thread_rev
        });
        if !matches {
            return;
        }
        match *result {
            Ok(detail) => {
                self.workspace.update_detail(id, detail);
                self.publish();
            }
            Err(error) => {
                if matches!(
                    &error,
                    viz_rpc::Error::Rpc(rpc) if rpc.code == ErrorCode::NotFound
                ) {
                    self.open_threads.remove(id);
                    self.subs.remove(id);
                    self.workspace.remove_thread(id);
                    self.publish();
                } else {
                    tracing::debug!(%error, %id, "refreshing thread detail failed");
                }
            }
        }
    }
}
