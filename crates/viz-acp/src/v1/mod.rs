//! The ACP v1 adapter: the only code that speaks v1.
//!
//! The core models sessions in v2's terms. This module translates a v1
//! connection into them and keeps every v1-only behavior to itself:
//!
//! - The prompt's response ends a v1 turn, so the adapter reports `running`
//!   when it sends a prompt and turns the response into the `idle` state update
//!   (an error response into an `error` stop).
//! - v1 has no state updates outside a prompt, so an autonomous turn ends by
//!   [`quiet::Quiet`]'s inference instead.
//! - `session/load` replays history that viz already has; [`ReplayWatch`]
//!   abandons a load whose replay goes quiet without a response.
//! - Client-owned terminals ([`crate::local_io`]) and the terminal stream some
//!   harnesses tuck into tool call `_meta` become v2 terminal updates.
//! - Legacy modes become one more config option ([`modes::LEGACY_MODE`]).
//! - Full-text edits become v2 diffs with a whole-file patch ([`patch`]).
//!
//! Removing v1 support is removing this module and `local_io`.

mod modes;
mod patch;
pub mod quiet;
mod session;
mod updates;

use std::time::Duration;

pub use agent_client_protocol::v1::schema as wire;
use agent_client_protocol::{
    JsonRpcMessage as _, JsonRpcResponse as _, RawJsonRpcId, RawJsonRpcRequest, RawJsonRpcResponse,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::watch;
use viz_protocol::AgentInfo;

pub use self::{
    modes::LEGACY_MODE,
    session::{fork, open, prompt, session_options, set_option},
};
use crate::{
    ClientEvents,
    connection::Event,
    interaction::{Answer, Incoming},
    local_io::{Host, TerminalAccess},
    options::Capabilities,
    schema::{
        self, ErrorStopReason, IdleStateUpdate, RunningStateUpdate, SessionConfigOption, SessionId,
        SessionUpdate, StateUpdate, StopReason, UpdateSessionNotification,
    },
};

#[cfg(test)]
pub fn patch_diff(path: &std::path::Path, old_text: Option<&str>, new_text: &str) -> schema::Diff {
    patch::diff(path, old_text, new_text)
}

/// Converts a value between two schema types that share a wire shape.
pub fn reshape<T: Serialize, U: DeserializeOwned>(value: &T) -> serde_json::Result<U> {
    serde_json::from_value(serde_json::to_value(value)?)
}

/// Serves request `id` in v2's shape, which it shares, or answers that it
/// does not fit.
fn as_v2<T: Serialize, U: DeserializeOwned>(
    id: RawJsonRpcId,
    request: &T,
    serve: impl FnOnce(RawJsonRpcId, U) -> Option<RawJsonRpcResponse>,
) -> Option<RawJsonRpcResponse> {
    match reshape(request) {
        Ok(request) => serve(id, request),
        Err(error) => Some(crate::interaction::response(
            id,
            Err(agent_client_protocol::Error::into_internal_error(error)),
        )),
    }
}

/// The `initialize` request a v1 harness needs: v1 names its capabilities
/// `clientCapabilities`, so a v2 request reaches it with none.
pub fn initialize(events: &ClientEvents) -> wire::InitializeRequest {
    let caps = wire::ClientCapabilities::new()
        .terminal(events.terminals == TerminalAccess::Local)
        .plan(wire::PlanCapabilities::new())
        .subagents(wire::SubagentCapabilities::new())
        .session(
            wire::ClientSessionCapabilities::new()
                .compaction(wire::CompactionCapabilities::new())
                .notices(wire::NoticeCapabilities::new())
                .config_options(
                    wire::SessionConfigOptionsCapabilities::new()
                        .boolean(wire::BooleanConfigOptionCapabilities::new()),
                ),
        );
    let caps = if events.requests.is_some() {
        caps.elicitation(
            wire::ElicitationCapabilities::new()
                .form(wire::ElicitationFormCapabilities::new())
                .url(wire::ElicitationUrlCapabilities::new()),
        )
    } else {
        caps
    };
    wire::InitializeRequest::new(agent_client_protocol::schema::ProtocolVersion::V1)
        .client_capabilities(caps)
        .client_info(
            wire::Implementation::new("viz", env!("CARGO_PKG_VERSION")).title("viz".to_owned()),
        )
}

/// What a v1 harness offers.
pub const fn capabilities(initialized: &wire::InitializeResponse) -> Capabilities {
    let agent = &initialized.agent_capabilities;
    let session = &agent.session_capabilities;
    let prompt = &agent.prompt_capabilities;
    Capabilities {
        load: agent.load_session,
        resume: session.resume.is_some(),
        fork: session.fork.is_some(),
        close: session.close.is_some(),
        delete: session.delete.is_some(),
        options: session.options.is_some(),
        title: session.title.is_some(),
        archive: session.archive.is_some(),
        additional_directories: session.additional_directories.is_some(),
        system_prompt: session.system_prompt.is_some(),
        mcp_acp: agent.mcp_capabilities.acp,
        // Every v1 harness runs stdio MCP servers.
        mcp_stdio: true,
        image: prompt.image,
        audio: prompt.audio,
        embedded_context: prompt.embedded_context,
    }
}

pub fn agent_info(initialized: &wire::InitializeResponse) -> Option<AgentInfo> {
    initialized.agent_info.as_ref().map(|info| AgentInfo {
        name: info.name.clone(),
        version: info.version.clone(),
        title: info.title.clone(),
    })
}

/// The actor-side half of a v1 connection.
pub struct Inbound {
    host: Host,
    translator: updates::Translator,
}

impl Inbound {
    pub fn new(host: Host) -> Self {
        Self {
            host,
            translator: updates::Translator::default(),
        }
    }

    /// The core events of one notification; `replays` see each session
    /// update first.
    pub fn notification<'a>(
        &mut self,
        method: &str,
        params: &Value,
        replays: impl Iterator<Item = &'a ReplayWatch>,
    ) -> Vec<Event> {
        if !wire::AgentNotification::matches_method(method) {
            return Vec::new();
        }
        match wire::AgentNotification::parse_message(method, params) {
            Ok(wire::AgentNotification::SessionNotification(notification)) => {
                for replay in replays {
                    replay.observe(&notification);
                }
                let session = SessionId::new(notification.session_id.0.as_ref());
                self.translator
                    .update(notification.update)
                    .into_iter()
                    .map(|update| {
                        Event::Update(Box::new(UpdateSessionNotification::new(
                            session.clone(),
                            update,
                        )))
                    })
                    .collect()
            }
            Ok(wire::AgentNotification::CompleteElicitationNotification(complete)) => {
                vec![Event::ElicitationComplete(
                    complete.elicitation_id.0.to_string(),
                )]
            }
            Ok(_) => Vec::new(),
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "invalid ACP notification"
                );
                Vec::new()
            }
        }
    }

    /// Dispatches one harness request: terminals run here, and questions go to
    /// the core in v2's shape.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; requests this client does not serve share the fallback"
    )]
    pub async fn request(
        &mut self,
        incoming: &mut Incoming,
        request: RawJsonRpcRequest,
    ) -> Option<RawJsonRpcResponse> {
        let RawJsonRpcRequest { id, method, params } = request;
        if let Some(refused) = incoming.refuse(&id, &method) {
            return Some(refused);
        }
        let params = params.map_or(
            Value::Null,
            agent_client_protocol::RawJsonRpcParams::into_value,
        );
        let request = match wire::AgentRequest::parse_message(&method, &params) {
            Ok(request) => request,
            Err(error) => return Some(crate::interaction::response(id, Err(error))),
        };
        let host = &mut self.host;
        let result = match request {
            wire::AgentRequest::RequestPermissionRequest(request) => {
                return Some(Incoming::permission(
                    id,
                    &permission(&request),
                    encode_permission,
                ));
            }
            wire::AgentRequest::CreateElicitationRequest(request) => {
                return as_v2(id, &request, |id, request| {
                    incoming.elicit(id, request, encode_elicitation)
                });
            }
            wire::AgentRequest::MessageMcpRequest(request) => {
                return as_v2(id, &request, |id, request| incoming.serve_tool(id, request));
            }
            wire::AgentRequest::WaitForTerminalExitRequest(request) => {
                host.flush();
                let session = request.session_id.0.to_string();
                let wait = host.wait_for_exit(&request.session_id, &request.terminal_id);
                incoming.defer(id, Some(session), async move {
                    wait.await.and_then(|reply| reply.into_json(&method))
                });
                return None;
            }
            wire::AgentRequest::CreateTerminalRequest(request) => {
                host.create_terminal(request, &method).await
            }
            wire::AgentRequest::TerminalOutputRequest(request) => {
                host.terminal_output(&request, &method)
            }
            wire::AgentRequest::KillTerminalRequest(request) => {
                host.kill_terminal(&request, &method)
            }
            wire::AgentRequest::ReleaseTerminalRequest(request) => {
                host.release_terminal(&request, &method)
            }
            _ => Err(agent_client_protocol::Error::method_not_found()),
        };
        Some(crate::interaction::response(id, result))
    }

    /// Records the options and modes a session response carried, so later
    /// mode and option updates report the whole list.
    pub fn response(&mut self, method: &str, value: &Value) {
        if !matches!(
            method,
            "session/new"
                | "session/load"
                | "session/resume"
                | "session/fork"
                | "session/options"
                | "session/set_config_option"
        ) {
            return;
        }
        let options: Option<Vec<wire::SessionConfigOption>> = value
            .get("configOptions")
            .and_then(|options| serde_json::from_value(options.clone()).ok());
        let modes = value
            .get("modes")
            .and_then(|modes| serde_json::from_value(modes.clone()).ok());
        self.translator.modes.opened(options.as_deref(), modes);
    }

    /// Records a mode viz set with `session/set_mode`, returning the option
    /// list the core sees.
    pub fn mode_set(&mut self, mode: String) -> Vec<SessionConfigOption> {
        self.translator.modes.select(mode);
        self.translator.modes.options()
    }

    /// The option list the core sees, with legacy modes folded in.
    pub fn options(&self) -> Vec<SessionConfigOption> {
        self.translator.modes.options()
    }

    /// The core's view of a prompt the adapter just wrote: foreground work.
    pub fn prompt_sent(session: &str) -> UpdateSessionNotification {
        UpdateSessionNotification::new(
            session.to_owned(),
            SessionUpdate::StateUpdate(StateUpdate::Running(RunningStateUpdate::new())),
        )
    }

    /// The core's view of a v1 prompt response: the turn going idle, or
    /// stopping on the error. v1 cannot tell a rejected prompt from one that
    /// failed while running, so every error is an `error` stop.
    pub fn prompt_answered(
        session: &str,
        result: Result<Value, agent_client_protocol::Error>,
    ) -> UpdateSessionNotification {
        let idle = match result
            .and_then(|value| wire::PromptResponse::from_json("session/prompt", value))
        {
            Ok(response) => {
                let stop = match response.stop_reason {
                    wire::StopReason::EndTurn => StopReason::EndTurn,
                    wire::StopReason::MaxTokens => StopReason::MaxTokens,
                    wire::StopReason::MaxTurnRequests => StopReason::MaxTurnRequests,
                    wire::StopReason::Refusal => StopReason::Refusal,
                    wire::StopReason::Cancelled => StopReason::Cancelled,
                    // A reason v1 adds later reads as v2's open-ended form.
                    other => reshape(&other).unwrap_or(StopReason::EndTurn),
                };
                let idle = IdleStateUpdate::new().stop_reason(stop);
                match response
                    .usage
                    .and_then(|usage| reshape::<_, schema::Usage>(&usage).ok())
                {
                    Some(usage) => idle.usage(usage),
                    None => idle,
                }
            }
            Err(error) => IdleStateUpdate::new().stop_reason(StopReason::Error(
                ErrorStopReason::new().error(schema::Error::from(error)),
            )),
        };
        UpdateSessionNotification::new(
            session.to_owned(),
            SessionUpdate::StateUpdate(StateUpdate::Idle(idle)),
        )
    }

    /// Waits for terminal output or an exit.
    pub async fn terminal_activity(&mut self) {
        self.host.update().await;
    }

    /// Makes delivered terminal output visible, returning a snapshot update
    /// for each terminal that changed since the last call.
    pub fn terminal_snapshots(&mut self) -> Vec<UpdateSessionNotification> {
        self.host.flush();
        self.host.changed()
    }

    /// Stops the session's terminals: v1 terminals belong to the client.
    pub fn cancel_session(&self, session: &str) {
        self.host.cancel_session(session);
    }

    pub async fn shutdown(&mut self) {
        self.host.shutdown().await;
    }

    pub fn close_events(&mut self) {
        self.host.close_events();
    }
}

/// A v1 permission request as v2 asks it: titled by its tool call.
fn permission(request: &wire::RequestPermissionRequest) -> schema::RequestPermissionRequest {
    let options = request
        .options
        .iter()
        .filter_map(|option| reshape(option).ok())
        .collect();
    let title = request
        .tool_call
        .fields
        .title
        .clone()
        .unwrap_or_else(|| "Permission".to_owned());
    schema::RequestPermissionRequest::new(request.session_id.0.as_ref(), title, options)
}

fn encode_permission(response: &schema::RequestPermissionResponse) -> Answer {
    let response: wire::RequestPermissionResponse =
        reshape(response).map_err(agent_client_protocol::Error::into_internal_error)?;
    response.into_json("session/request_permission")
}

fn encode_elicitation(response: &schema::CreateElicitationResponse) -> Answer {
    let response: wire::CreateElicitationResponse =
        reshape(response).map_err(agent_client_protocol::Error::into_internal_error)?;
    response.into_json("elicitation/create")
}

/// How long a `session/load` replay may go quiet before the load is
/// abandoned: some harnesses replay history and never answer the request.
const REPLAY_QUIET: Duration = Duration::from_secs(2);

/// Watches the history replay of one `session/load`.
pub struct ReplayWatch {
    session: String,
    activity: watch::Sender<Option<tokio::time::Instant>>,
}

impl ReplayWatch {
    pub fn new(session: &str) -> (Self, watch::Receiver<Option<tokio::time::Instant>>) {
        let (activity, observed) = watch::channel(None);
        (
            Self {
                session: session.to_owned(),
                activity,
            },
            observed,
        )
    }

    fn observe(&self, notification: &wire::SessionNotification) {
        if notification.session_id.0.as_ref() == self.session && replays_turn(&notification.update)
        {
            self.activity
                .send_replace(Some(tokio::time::Instant::now()));
        }
    }
}

/// Whether a replayed update is conversation history rather than session
/// metadata.
const fn replays_turn(update: &wire::SessionUpdate) -> bool {
    matches!(
        update,
        wire::SessionUpdate::UserMessageChunk(_)
            | wire::SessionUpdate::AgentMessageChunk(_)
            | wire::SessionUpdate::AgentThoughtChunk(_)
            | wire::SessionUpdate::ToolCall(_)
            | wire::SessionUpdate::ToolCallUpdate(_)
            | wire::SessionUpdate::Plan(_)
            | wire::SessionUpdate::PlanUpdate(_)
            | wire::SessionUpdate::PlanRemoved(_)
            | wire::SessionUpdate::CompactionUpdate(_)
            | wire::SessionUpdate::CompactionSummaryChunk(_)
            | wire::SessionUpdate::SessionMessage(_)
            | wire::SessionUpdate::SessionMessageChunk(_)
    )
}

/// Resolves once a watched replay has gone [`REPLAY_QUIET`] after its last
/// update; never, if it never starts.
pub async fn replay_quiet(mut activity: watch::Receiver<Option<tokio::time::Instant>>) {
    loop {
        let last = *activity.borrow_and_update();
        if let Some(last) = last {
            tokio::select! {
                biased;
                change = activity.changed() => {
                    if change.is_err() {
                        return std::future::pending().await;
                    }
                }
                () = tokio::time::sleep_until(last + REPLAY_QUIET) => return,
            }
        } else if activity.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}
