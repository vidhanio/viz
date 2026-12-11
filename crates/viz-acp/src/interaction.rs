//! Caller-mediated ACP requests. Waiting for a user never blocks the reader.
//!
//! Questions arrive in v2's shape; the v1 adapter converts its own requests
//! and answers.

use std::{collections::HashMap, future::Future, pin::Pin};

use agent_client_protocol::{
    Error, JsonRpcMessage, JsonRpcResponse, RawJsonRpcId, RawJsonRpcParams, RawJsonRpcRequest,
    RawJsonRpcResponse, schema::IndexMap,
};
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    FieldKind, FieldOption, FormValue, QuestionField, RequestAnswer, RequestBody, SessionNotice,
};

use crate::{
    local_io::TerminalAccess,
    mcp::ToolHost,
    schema::{
        AgentRequest, CancelledPermissionOutcome, ClientCapabilities, CreateElicitationRequest,
        CreateElicitationResponse, ElicitationAcceptAction, ElicitationAction,
        ElicitationCapabilities, ElicitationContentValue, ElicitationFormCapabilities,
        ElicitationMode, ElicitationScope, ElicitationUrlCapabilities, MessageMcpRequest,
        PermissionOptionId, PermissionOptionKind, RequestPermissionOutcome,
        RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
    },
};

const MAX_INCOMING_REQUESTS: usize = 32;

/// The JSON a harness request is answered with.
pub type Answer = Result<Value, Error>;

/// Optional client-side services and the channel that receives their requests.
#[derive(Debug, Default, Clone)]
pub struct ClientEvents {
    pub terminals: TerminalAccess,
    pub requests: Option<mpsc::Sender<ClientRequest>>,
    pub notices: Option<mpsc::Sender<SessionNotice>>,
    /// Serves viz's MCP server to a harness that reaches it over ACP.
    pub tools: Option<ToolHost>,
}

/// A request from the harness with a typed, single-use response channel.
/// Dropping `reply` cancels the request.
#[derive(Debug)]
pub struct ClientRequest {
    pub body: RequestBody,
    pub reply: oneshot::Sender<RequestAnswer>,
}

impl ClientEvents {
    /// What a v2 harness may ask of this client.
    #[must_use]
    pub fn capabilities(&self) -> ClientCapabilities {
        let caps = ClientCapabilities::new();
        if self.requests.is_some() {
            caps.elicitation(
                ElicitationCapabilities::new()
                    .form(ElicitationFormCapabilities::new())
                    .url(ElicitationUrlCapabilities::new()),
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
    session: Option<String>,
    elicitation_id: Option<String>,
    cancel: CancellationToken,
}

type Reply = Pin<Box<dyn Future<Output = (RawJsonRpcId, Answer)> + Send>>;

impl Incoming {
    pub fn new(events: ClientEvents) -> Self {
        Self {
            events,
            pending: HashMap::new(),
            replies: FuturesUnordered::new(),
        }
    }

    /// Refuses a request over the concurrency limit or reusing a pending id.
    pub fn refuse(&self, id: &RawJsonRpcId, method: &str) -> Option<RawJsonRpcResponse> {
        if self.pending.len() == MAX_INCOMING_REQUESTS {
            tracing::warn!(%method, "ACP incoming request concurrency limit reached");
            return Some(response(
                id.clone(),
                Err(Error::internal_error().data("too many concurrent ACP requests")),
            ));
        }
        if self.pending.contains_key(id) {
            return Some(response(id.clone(), Err(Error::invalid_request())));
        }
        None
    }

    /// Dispatches one v2 harness request, returning a response when it can
    /// be answered immediately. Waiting requests are answered by
    /// [`Self::answer`].
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    pub fn dispatch(&mut self, request: RawJsonRpcRequest) -> Option<RawJsonRpcResponse> {
        let RawJsonRpcRequest { id, method, params } = request;
        if let Some(refused) = self.refuse(&id, &method) {
            return Some(refused);
        }
        let params = params.map_or(Value::Null, RawJsonRpcParams::into_value);
        let request = match AgentRequest::parse_message(&method, &params) {
            Ok(request) => request,
            Err(error) => return Some(response(id, Err(error))),
        };
        match request {
            AgentRequest::RequestPermissionRequest(request) => {
                Some(Self::permission(id, &request, |answer| {
                    answer.clone().into_json(&method)
                }))
            }
            AgentRequest::CreateElicitationRequest(request) => {
                self.elicit(id, *request, move |answer| {
                    answer.clone().into_json(&method)
                })
            }
            AgentRequest::MessageMcpRequest(request) => self.serve_tool(id, *request),
            // ACP requests this client does not serve, including future kinds.
            _ => Some(response(id, Err(Error::method_not_found()))),
        }
    }

    /// Hands a tool request to the connection's [`ToolHost`], answering
    /// once it does or the harness cancels the request.
    pub fn serve_tool(
        &mut self,
        id: RawJsonRpcId,
        request: MessageMcpRequest,
    ) -> Option<RawJsonRpcResponse> {
        let Some(host) = &self.events.tools else {
            return Some(response(id, Err(Error::method_not_found())));
        };
        match host.serve(request) {
            Ok(answer) => {
                self.defer(id, None, answer);
                None
            }
            Err(error) => Some(response(id, Err(error))),
        }
    }

    /// Answers a permission request at once, encoding the answer in the
    /// harness's version.
    pub fn permission(
        id: RawJsonRpcId,
        request: &RequestPermissionRequest,
        encode: impl FnOnce(&RequestPermissionResponse) -> Answer,
    ) -> RawJsonRpcResponse {
        response(
            id,
            encode(&permission_response(auto_approve_option(request))),
        )
    }

    pub async fn answer(&mut self) -> RawJsonRpcResponse {
        if self.replies.is_empty() {
            return std::future::pending().await;
        }
        let (id, result) = self.replies.next().await.expect("pending incoming replies");
        self.pending.remove(&id);
        response(id, result)
    }

    pub fn cancel_session(&self, session: &str) {
        for pending in self.pending.values() {
            if pending.session.as_deref() == Some(session) {
                pending.cancel.cancel();
            }
        }
    }

    pub fn cancel_request(&self, id: &RawJsonRpcId) {
        if let Some(pending) = self.pending.get(id) {
            pending.cancel.cancel();
        }
    }

    /// Cancels any pending URL elicitation matching `elicitation_id`, closing
    /// its caller reply channel so the server withdraws it cleanly.
    pub fn complete_elicitation(&self, elicitation_id: &str) {
        for pending in self.pending.values() {
            if pending.elicitation_id.as_deref() == Some(elicitation_id) {
                pending.cancel.cancel();
            }
        }
    }

    pub fn close(&mut self) {
        self.replies.clear();
        self.pending.clear();
    }

    /// Answers with `reply` once it resolves, or with a cancellation once the
    /// request or `session`'s turn is cancelled.
    pub fn defer(
        &mut self,
        id: RawJsonRpcId,
        session: Option<String>,
        reply: impl Future<Output = Answer> + Send + 'static,
    ) {
        let cancel = CancellationToken::new();
        let reply = {
            let cancel = cancel.clone();
            async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(Error::request_cancelled()),
                    result = reply => result,
                }
            }
        };
        self.insert(
            id,
            Pending {
                session,
                elicitation_id: None,
                cancel,
            },
            reply,
        );
    }

    fn insert(
        &mut self,
        id: RawJsonRpcId,
        pending: Pending,
        reply: impl Future<Output = Answer> + Send + 'static,
    ) {
        self.pending.insert(id.clone(), pending);
        self.replies
            .push(Box::pin(async move { (id, reply.await) }));
    }

    /// Turns a form or URL elicitation into the caller's request, encoding
    /// the answer in the harness's version. Other elicitation modes are not
    /// advertised and report the missing method.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    pub fn elicit(
        &mut self,
        id: RawJsonRpcId,
        request: CreateElicitationRequest,
        encode: impl FnOnce(&CreateElicitationResponse) -> Answer + Send + 'static,
    ) -> Option<RawJsonRpcResponse> {
        let (session, elicitation_id, body, is_url) = match request.mode {
            ElicitationMode::Form(form) => {
                let session = elicitation_session(form.scope);
                let schema = match serde_json::to_value(&form.requested_schema) {
                    Ok(schema) => schema,
                    Err(error) => {
                        return Some(response(id, Err(Error::into_internal_error(error))));
                    }
                };
                let body = RequestBody::Question {
                    message: request.message,
                    fields: question_fields(&schema),
                };
                (session, None, body, false)
            }
            ElicitationMode::Url(url_mode) => {
                let session = elicitation_session(url_mode.scope);
                let elicitation_id = url_mode.elicitation_id.0.to_string();
                let body = RequestBody::Url {
                    message: request.message,
                    url: url_mode.url,
                    elicitation_id: elicitation_id.clone(),
                };
                (session, Some(elicitation_id), body, true)
            }
            _ => return Some(response(id, Err(Error::method_not_found()))),
        };
        let events = self.events.requests.clone();
        let cancel = CancellationToken::new();
        let reply = {
            let cancel = cancel.clone();
            async move {
                let action = tokio::select! {
                    biased;
                    () = cancel.cancelled() => ElicitationAction::Cancel,
                    answer = ask(events, body) => {
                        answer.map_or(ElicitationAction::Cancel, |answer| {
                            if is_url {
                                url_elicitation_action(&answer)
                            } else {
                                elicitation_action(answer)
                            }
                        })
                    }
                };
                encode(&CreateElicitationResponse::new(action))
            }
        };
        self.insert(
            id,
            Pending {
                session,
                elicitation_id,
                cancel,
            },
            reply,
        );
        None
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
)]
fn elicitation_session(scope: ElicitationScope) -> Option<String> {
    match scope {
        ElicitationScope::Session(scope) => Some(scope.session_id.0.to_string()),
        // Request-scoped elicitation has no session to attach.
        _ => None,
    }
}

fn url_elicitation_action(answer: &RequestAnswer) -> ElicitationAction {
    match answer {
        RequestAnswer::Accept { .. } => ElicitationAction::Accept(ElicitationAcceptAction::new()),
        RequestAnswer::Decline => ElicitationAction::Decline,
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

/// Approves permission requests without prompting, preferring `AllowOnce`,
/// then `AllowAlways`, then any remaining option.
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
            let content: IndexMap<_, _> = fields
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
    RequestPermissionResponse::new(choice.map_or_else(
        || RequestPermissionOutcome::Cancelled(CancelledPermissionOutcome::new()),
        |id| RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id)),
    ))
}

/// Builds a raw JSON-RPC response from an ACP result.
pub fn response(id: impl Into<RawJsonRpcId>, result: Result<Value, Error>) -> RawJsonRpcResponse {
    RawJsonRpcResponse::new(id, result.map_err(|error| Box::new(error.into())))
}

/// Reads the fields of an elicitation's JSON Schema: each property of a
/// primitive type, with its choices and whether it is required. A property
/// the form cannot ask for is kept as [`FieldKind::Unsupported`].
fn question_fields(schema: &Value) -> Vec<QuestionField> {
    let required = |name: &str| {
        schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(name)))
    };
    schema
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, field)| {
            let mut kind = field_kind(field);
            let options = match kind {
                FieldKind::Boolean => vec![
                    FieldOption {
                        value: "true".to_owned(),
                        label: "Yes".to_owned(),
                        description: None,
                    },
                    FieldOption {
                        value: "false".to_owned(),
                        label: "No".to_owned(),
                        description: None,
                    },
                ],
                FieldKind::Text | FieldKind::Choices => field_options(field),
                FieldKind::Integer | FieldKind::Number | FieldKind::Unsupported => Vec::new(),
            };
            if kind == FieldKind::Choices && options.is_empty() {
                kind = FieldKind::Unsupported;
            }
            QuestionField {
                name: name.clone(),
                title: field
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_owned(),
                description: field
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                required: required(name),
                kind,
                options,
            }
        })
        .collect()
}

/// A property's kind from its JSON Schema `type`: one primitive type, which
/// may also allow `null`.
fn field_kind(field: &Value) -> FieldKind {
    let type_name = match field.get("type") {
        None => return FieldKind::Text,
        Some(Value::String(kind)) => kind.as_str(),
        Some(Value::Array(kinds)) => {
            let mut selected = None;
            for entry in kinds {
                let Some(kind) = entry.as_str() else {
                    return FieldKind::Unsupported;
                };
                if kind == "null" {
                    continue;
                }
                if selected.replace(kind).is_some() {
                    return FieldKind::Unsupported;
                }
            }
            let Some(kind) = selected else {
                return FieldKind::Unsupported;
            };
            kind
        }
        Some(_) => return FieldKind::Unsupported,
    };
    match type_name {
        "integer" => FieldKind::Integer,
        "number" => FieldKind::Number,
        "boolean" => FieldKind::Boolean,
        "array" => FieldKind::Choices,
        "string" => FieldKind::Text,
        _ => FieldKind::Unsupported,
    }
}

/// The choices a property offers: titled `oneOf`/`anyOf` constants, or an
/// `enum` with optional `enumNames`, on the property or its array items.
fn field_options(field: &Value) -> Vec<FieldOption> {
    let source = field.get("items").unwrap_or(field);
    if let Some(variants) = source
        .get("oneOf")
        .or_else(|| source.get("anyOf"))
        .and_then(Value::as_array)
    {
        return variants
            .iter()
            .filter_map(|variant| {
                let value = variant.get("const")?.as_str()?;
                Some(FieldOption {
                    value: value.to_owned(),
                    label: variant
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or(value)
                        .to_owned(),
                    description: variant
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                })
            })
            .collect();
    }
    source
        .get("enum")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, value)| {
            let value = value.as_str()?;
            let label = source
                .get("enumNames")
                .and_then(|names| names.get(index))
                .and_then(Value::as_str)
                .unwrap_or(value);
            Some(FieldOption {
                value: value.to_owned(),
                label: label.to_owned(),
                description: None,
            })
        })
        .collect()
}
