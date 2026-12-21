//! Subagent delegation RPC handlers.

use std::time::Duration;

use viz_protocol::{Response, RpcError, methods};

use super::Rpc;
use crate::agents;

impl Rpc {
    pub(super) async fn agent_spawn(
        &self,
        params: methods::AgentSpawn,
    ) -> Result<Response, RpcError> {
        self.agents
            .spawn(agents::Spawn {
                parent_id: params.parent_id,
                prompt: params.prompt,
                title: params.title,
                env: params.env,
                worktree: params.worktree,
                harness: params.harness,
                settings: params.settings,
                dedup_key: params.dedup_key,
            })
            .await
            .map(Response::Child)
    }

    pub(super) async fn agent_list(
        &self,
        params: methods::AgentList,
    ) -> Result<Response, RpcError> {
        self.agents
            .list(params.parent_id)
            .await
            .map(|children| Response::Children { children })
    }

    pub(super) async fn agent_show(
        &self,
        params: methods::AgentShow,
    ) -> Result<Response, RpcError> {
        self.agents.show(params.child).await.map(Response::Child)
    }

    pub(super) async fn agent_show_local(
        &self,
        params: methods::AgentShowLocal,
    ) -> Result<Response, RpcError> {
        Ok(Response::Child(
            self.threads
                .child_summary(params.thread_id, &self.environment)
                .await?,
        ))
    }

    pub(super) async fn agent_send(
        &self,
        params: methods::AgentSend,
    ) -> Result<Response, RpcError> {
        let outcome = self
            .agents
            .send(params.child, params.text, params.attachments)
            .await?;
        Ok(Response::Send(outcome))
    }

    pub(super) async fn agent_wait(
        &self,
        params: methods::AgentWait,
    ) -> Result<Response, RpcError> {
        self.agents
            .wait(params.child, params.timeout_ms.map(Duration::from_millis))
            .await
            .map(|outcome| Response::Wait { outcome })
    }

    pub(super) async fn agent_answer(
        &self,
        params: methods::AgentAnswer,
    ) -> Result<Response, RpcError> {
        self.agents
            .answer(params.child, params.request_id, params.answer)
            .await
            .map(|()| Response::Ok)
    }

    pub(super) async fn agent_cancel(
        &self,
        params: methods::AgentCancel,
    ) -> Result<Response, RpcError> {
        self.agents
            .cancel(params.child)
            .await
            .map(|()| Response::Ok)
    }
}
