//! Caller-mediated ACP requests. Waiting for a user never blocks the reader.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
};

use agent_client_protocol::{
    Error, JsonRpcMessage, JsonRpcResponse, RawJsonRpcId, RawJsonRpcMessage, RawJsonRpcParams,
    RawJsonRpcRequest,
};
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_protocol::{FormValue, RequestAnswer, RequestBody};

use crate::{
    local_io::{Host, TerminalAccess},
    schema::{
        AgentRequest, BooleanConfigOptionCapabilities, ClientCapabilities,
        ClientSessionCapabilities, CompactionCapabilities, CreateElicitationResponse,
        ElicitationAcceptAction, ElicitationAction, ElicitationCapabilities,
        ElicitationContentValue, ElicitationFormCapabilities, ElicitationMode, ElicitationScope,
        PermissionOptionId, PermissionOptionKind, PlanCapabilities, RequestPermissionOutcome,
        RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
        SessionConfigOptionsCapabilities, SessionId,
    },
};

/// Optional client-side services and the channel that receives their requests.
#[derive(Debug, Default, Clone)]
pub struct ClientEvents {
    pub terminals: TerminalAccess,
    pub requests: Option<mpsc::Sender<ClientRequest>>,
}

/// A request from the harness with a typed, single-use response channel.
/// Dropping `reply` cancels the request.
#[derive(Debug)]
pub struct ClientRequest {
    pub body: RequestBody,
    pub reply: oneshot::Sender<RequestAnswer>,
}

impl ClientEvents {
    #[must_use]
    pub fn capabilities(&self) -> ClientCapabilities {
        let caps = ClientCapabilities::new()
            .terminal(self.terminals == TerminalAccess::Local)
            .plan(PlanCapabilities::new())
            .session(
                ClientSessionCapabilities::new()
                    .compaction(CompactionCapabilities::new())
                    .config_options(
                        SessionConfigOptionsCapabilities::new()
                            .boolean(BooleanConfigOptionCapabilities::new()),
                    ),
            );
        if self.requests.is_some() {
            caps.elicitation(
                ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()),
            )
        } else {
            caps
        }
    }
}

pub struct Incoming {
    events: ClientEvents,
    pending: HashMap<RawJsonRpcId, Pending>,
    replies: FuturesUnordered<Reply>,
}

struct Pending {
    session: Option<SessionId>,
    cancel: CancellationToken,
}

type Reply = Pin<Box<dyn Future<Output = (RawJsonRpcId, Result<Value, Error>)> + Send>>;

impl Incoming {
    pub fn new(events: ClientEvents) -> Self {
        Self {
            events,
            pending: HashMap::new(),
            replies: FuturesUnordered::new(),
        }
    }

    pub async fn dispatch(
        &mut self,
        host: &mut Host,
        request: RawJsonRpcRequest,
        limit: usize,
    ) -> Option<RawJsonRpcMessage> {
        let RawJsonRpcRequest {
            id, method, params, ..
        } = request;
        if self.pending.len() == limit {
            tracing::warn!(%method, "ACP incoming request concurrency limit reached");
            return Some(RawJsonRpcMessage::response(
                id,
                Err(Error::internal_error().data("too many concurrent ACP requests")),
            ));
        }
        if self.pending.contains_key(&id) {
            return Some(RawJsonRpcMessage::response(
                id,
                Err(Error::invalid_request()),
            ));
        }
        let params = params.map_or(Value::Null, RawJsonRpcParams::into_value);
        let work = match Work::parse(&method, &params) {
            Ok(work) => work,
            Err(error) => return Some(RawJsonRpcMessage::response(id, Err(error))),
        };
        let cancel = CancellationToken::new();
        let session = work.session();
        match work {
            Work::Permission(request) => {
                let result = permission_response(auto_approve_option(&request)).into_json(&method);
                Some(RawJsonRpcMessage::response(id, result))
            }
            Work::Host(request) => {
                host.flush();
                if let AgentRequest::WaitForTerminalExitRequest(request) = *request {
                    let wait = host.wait_for_exit(&request.session_id, &request.terminal_id);
                    self.pending.insert(
                        id.clone(),
                        Pending {
                            session,
                            cancel: cancel.clone(),
                        },
                    );
                    self.replies.push(Box::pin(async move {
                        let result = tokio::select! {
                            biased;
                            () = cancel.cancelled() => Err(Error::request_cancelled()),
                            result = wait => result.and_then(|reply| reply.into_json(&method)),
                        };
                        (id, result)
                    }));
                    None
                } else {
                    let result = host.handle(&request, &method).await;
                    Some(RawJsonRpcMessage::response(id, result))
                }
            }
            Work::Elicitation { body, .. } => {
                let events = self.events.requests.clone();
                self.pending.insert(
                    id.clone(),
                    Pending {
                        session,
                        cancel: cancel.clone(),
                    },
                );
                self.replies.push(Box::pin(async move {
                    let action = tokio::select! {
                        biased;
                        () = cancel.cancelled() => ElicitationAction::Cancel,
                        answer = ask(events, body) => {
                            answer.map_or(ElicitationAction::Cancel, elicitation_action)
                        }
                    };
                    (
                        id,
                        CreateElicitationResponse::new(action).into_json(&method),
                    )
                }));
                None
            }
        }
    }

    pub async fn answer(&mut self) -> RawJsonRpcMessage {
        if self.replies.is_empty() {
            return std::future::pending().await;
        }
        let (id, result) = self.replies.next().await.expect("pending incoming replies");
        self.pending.remove(&id);
        RawJsonRpcMessage::response(id, result)
    }

    pub fn cancel_session(&self, session: &str) {
        for pending in self.pending.values() {
            if pending
                .session
                .as_ref()
                .is_some_and(|id| id.0.as_ref() == session)
            {
                pending.cancel.cancel();
            }
        }
    }

    pub fn cancel_request(&self, id: &RawJsonRpcId) {
        if let Some(pending) = self.pending.get(id) {
            pending.cancel.cancel();
        }
    }

    pub fn close(&mut self) {
        self.replies.clear();
        self.pending.clear();
    }
}

enum Work {
    Permission(Box<RequestPermissionRequest>),
    Elicitation {
        body: RequestBody,
        session: Option<SessionId>,
    },
    Host(Box<AgentRequest>),
}

impl Work {
    fn parse(method: &str, params: &Value) -> Result<Self, Error> {
        match AgentRequest::parse_message(method, params)? {
            AgentRequest::RequestPermissionRequest(request) => {
                Ok(Self::Permission(Box::new(request)))
            }
            AgentRequest::CreateElicitationRequest(request) => {
                let ElicitationMode::Form(form) = request.mode else {
                    return Err(Error::method_not_found());
                };
                let session = match form.scope {
                    ElicitationScope::Session(scope) => Some(scope.session_id),
                    _ => None,
                };
                let schema = serde_json::to_value(&form.requested_schema)
                    .map_err(Error::into_internal_error)?;
                Ok(Self::Elicitation {
                    body: RequestBody::Question {
                        message: request.message,
                        schema,
                    },
                    session,
                })
            }
            request @ (AgentRequest::CreateTerminalRequest(_)
            | AgentRequest::TerminalOutputRequest(_)
            | AgentRequest::WaitForTerminalExitRequest(_)
            | AgentRequest::KillTerminalRequest(_)
            | AgentRequest::ReleaseTerminalRequest(_)) => Ok(Self::Host(Box::new(request))),
            _ => Err(Error::method_not_found()),
        }
    }

    fn session(&self) -> Option<SessionId> {
        match self {
            Self::Permission(request) => Some(request.session_id.clone()),
            Self::Elicitation { session, .. } => session.clone(),
            Self::Host(request) => Some(host_session(request)?.clone()),
        }
    }
}

async fn ask(
    sender: Option<mpsc::Sender<ClientRequest>>,
    body: RequestBody,
) -> Option<RequestAnswer> {
    let sender = sender?;
    let (reply, answer) = oneshot::channel();
    sender.send(ClientRequest { body, reply }).await.ok()?;
    answer.await.ok()
}

/// Always approves permission requests without prompting, preferring
/// `AllowOnce`, then `AllowAlways`, then any remaining option.
fn auto_approve_option(request: &RequestPermissionRequest) -> Option<PermissionOptionId> {
    [
        PermissionOptionKind::AllowOnce,
        PermissionOptionKind::AllowAlways,
        PermissionOptionKind::RejectOnce,
        PermissionOptionKind::RejectAlways,
    ]
    .into_iter()
    .find_map(|wanted| {
        request
            .options
            .iter()
            .find(|option| option.kind == wanted)
            .map(|option| option.option_id.clone())
    })
    .or_else(|| {
        request
            .options
            .first()
            .map(|option| option.option_id.clone())
    })
}

fn elicitation_action(answer: RequestAnswer) -> ElicitationAction {
    match answer {
        RequestAnswer::Accept { fields } => {
            let content: BTreeMap<_, _> = fields
                .into_iter()
                .map(|(key, value)| {
                    let value = match value {
                        FormValue::Boolean(value) => ElicitationContentValue::Boolean(value),
                        FormValue::Number(number) => number.as_i64().map_or_else(
                            || ElicitationContentValue::Number(number.as_f64().unwrap_or_default()),
                            ElicitationContentValue::Integer,
                        ),
                        FormValue::Text(text) => ElicitationContentValue::String(text),
                        FormValue::Choices(choices) => {
                            ElicitationContentValue::StringArray(choices)
                        }
                    };
                    (key, value)
                })
                .collect();
            ElicitationAction::Accept(ElicitationAcceptAction::new().content(content))
        }
        RequestAnswer::Decline => ElicitationAction::Decline,
    }
}

fn permission_response(choice: Option<PermissionOptionId>) -> RequestPermissionResponse {
    RequestPermissionResponse::new(choice.map_or(RequestPermissionOutcome::Cancelled, |id| {
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id))
    }))
}

const fn host_session(request: &AgentRequest) -> Option<&SessionId> {
    match request {
        AgentRequest::CreateTerminalRequest(request) => Some(&request.session_id),
        AgentRequest::TerminalOutputRequest(request) => Some(&request.session_id),
        AgentRequest::WaitForTerminalExitRequest(request) => Some(&request.session_id),
        AgentRequest::KillTerminalRequest(request) => Some(&request.session_id),
        AgentRequest::ReleaseTerminalRequest(request) => Some(&request.session_id),
        _ => None,
    }
}
