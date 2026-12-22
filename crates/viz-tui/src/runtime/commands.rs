//! Async runtime jobs for `@` file browsing, thread settings updates, and
//! harness catalog refreshes.

use ratatui::backend::Backend;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{FileEntry, Patch, ThreadSettings, methods},
};

use super::{Runtime, jobs::Done};
use crate::Msg;

/// One coalesced file browse request plus its monotonic popup token.
#[derive(Debug, Clone)]
pub struct BrowseRequest {
    pub(crate) env: EnvId,
    pub(crate) root: String,
    pub(crate) query: String,
    pub(crate) request_id: u64,
}

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn browse_files(
        &mut self,
        env: EnvId,
        root: String,
        query: String,
        request_id: u64,
    ) {
        self.mention_pending = Some(BrowseRequest {
            env,
            root,
            query,
            request_id,
        });
        self.pump_browse();
    }

    pub(super) fn pump_browse(&mut self) {
        if self.mention_inflight.is_some() {
            return;
        }
        let Some(request) = self.mention_pending.take() else {
            return;
        };
        self.mention_inflight = Some(request.request_id);
        let fleet = self.fleet.clone();
        self.spawn(async move {
            let result = match fleet.client(&request.env) {
                Some(client) => client
                    .browse_files(&request.root, &request.query)
                    .await
                    .map_err(|error| error.to_string()),
                None => Err(format!("unknown environment {}", request.env)),
            };
            Done::MentionFiles {
                request_id: request.request_id,
                env: request.env,
                root: request.root,
                query: request.query,
                result,
            }
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "browse completion carries the request identity and typed result"
    )]
    pub(super) fn complete_mention_files(
        &mut self,
        request_id: u64,
        env: EnvId,
        root: String,
        query: String,
        result: Result<Vec<FileEntry>, String>,
    ) {
        self.mention_inflight = None;
        self.pump_browse();
        if let Err(error) = self.dispatch(Msg::MentionFilesLoaded {
            request_id,
            env,
            root,
            query,
            result,
        }) {
            self.app.notice = error.to_string();
        }
    }

    pub(super) fn update_thread(
        &mut self,
        key: ThreadKey,
        harness: Patch<String>,
        settings: ThreadSettings,
    ) {
        let fleet = self.fleet.clone();
        let env = key.env.clone();
        self.spawn(async move {
            let request = methods::ThreadUpdate {
                id: key.id.clone(),
                title: None,
                archived: None,
                unread: None,
                harness,
                settings: Some(settings),
            };
            let result = fleet
                .call(&env, request)
                .await
                .map(|detail| detail.summary)
                .map_err(|error| error.to_string());
            Done::Msg(Msg::ThreadUpdated { key, result })
        });
    }

    pub(super) fn refresh_harnesses(&mut self, env: EnvId) {
        let fleet = self.fleet.clone();
        self.spawn(async move {
            let result = fleet
                .refresh_harnesses(&env)
                .await
                .map(|_harnesses| ())
                .map_err(|error| error.to_string());
            Done::Msg(Msg::HarnessesRefreshed { env, result })
        });
    }

    pub(super) fn discover_thinking(&mut self, env: EnvId, harness: String, model: String) {
        let client = self.fleet.client(&env);
        self.spawn(async move {
            let result = match client {
                Some(client) => client
                    .discover_thinking(harness.clone(), model.clone())
                    .await
                    .map(|_catalog| ())
                    .map_err(|error| error.to_string()),
                None => Err(format!("unknown environment {env}")),
            };
            Done::Msg(Msg::ThinkingDiscovered {
                env,
                harness,
                model,
                result,
            })
        });
    }
}
