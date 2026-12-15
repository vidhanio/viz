//! A thread's viz tools, over MCP.
//!
//! Its harness reaches them one of two ways. Over its ACP connection, each
//! `mcp/message` arrives as a [`ToolCall`] for [`host`], addressed to its
//! session's segment binding as the server id. Otherwise it runs `viz mcp`,
//! whose connection presents that binding in its handshake and carries
//! newline-delimited JSON-RPC from then on, for [`serve`]. Either way every
//! request is admitted afresh from the binding: only while its segment is
//! its thread's open one, and, for a tool of the bot's turn, only while a
//! run is running there. The tools are the registry's operations open to
//! threads ([`MethodScope::THREAD`]), and in a bot's home those open to bots
//! ([`MethodScope::BOT`]) too, each acting as the thread. A tool's name is
//! its operation's, dotted names joined with `_`, and its description and
//! input schema derive from the operation's params type.

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader},
    sync::mpsc,
    task::JoinSet,
};
use viz_acp::{ToolFailure, ToolMessage};
use viz_protocol::{Method, MethodScope, SegmentBinding, flat_operations};

use crate::{
    error::Error,
    rpc::{CallCtx, Handle, Tenure},
    server::Server,
    workspace::ToolCall,
};

/// The MCP version this server speaks when the client asks for none it
/// knows.
const PROTOCOL: &str = "2025-06-18";

type ToolResult<'a> = Pin<Box<dyn Future<Output = Result<Value, Error>> + Send + 'a>>;

/// One operation, as a tool.
struct Tool {
    operation: &'static str,
    /// Who may call it; a session lists and calls only the tools open to it.
    scope: MethodScope,
    /// Its params type's JSON Schema, description included.
    schema: fn() -> schemars::Schema,
    call: for<'a> fn(&'a Server, &'a CallCtx, Value) -> ToolResult<'a>,
}

impl Tool {
    fn name(&self) -> String {
        self.operation.replace('.', "_")
    }

    /// How long a session holds it. A tool open to bots' agents acts for the
    /// bot's turn, so only a turn running in the session may call it; every
    /// tool open to threads lasts the segment.
    const fn tenure(&self) -> Tenure {
        if self.scope.intersects(MethodScope::BOT) && !self.scope.intersects(MethodScope::THREAD) {
            Tenure::Turn
        } else {
            Tenure::Segment
        }
    }

    /// The tool as `tools/list` describes it.
    fn describe(&self) -> Value {
        let mut schema = (self.schema)();
        let description = schema.remove("description");
        schema.remove("$schema");
        schema.remove("title");
        json!({
            "name": self.name(),
            "description": description,
            "inputSchema": schema,
        })
    }
}

/// Generates the tool table from the registry: every operation open to
/// threads or bots. An operation outside the arms below must be open to
/// neither, so a new agent scope fails to compile until it is listed here.
macro_rules! tools {
    // Built for each concrete type, which shows its handler's future `Send`.
    (@of $params:ty) => {
        Some(Tool {
            operation: <$params as Method>::NAME,
            scope: <$params as Method>::SCOPE,
            schema: || schemars::SchemaGenerator::default().into_root_schema_for::<$params>(),
            call: |server, ctx, arguments| {
                Box::pin(async move {
                    ctx.authorize::<$params>()?;
                    let input: $params = serde_json::from_value(arguments)
                        .map_err(|error| Error::invalid(format!("invalid arguments: {error}")))?;
                    let response = Handle::<$params>::handle(server, ctx, input).await?;
                    Ok(serde_json::to_value(<$params as Method>::response_value(response))?)
                })
            },
        })
    };
    (@tool $params:ty, THREAD) => { tools!(@of $params) };
    (@tool $params:ty, OP_THREAD) => { tools!(@of $params) };
    (@tool $params:ty, BOT) => { tools!(@of $params) };
    (@tool $params:ty, OP_BOT) => { tools!(@of $params) };
    (@tool $params:ty, $scope:ident) => {{
        const {
            assert!(!<$params as Method>::SCOPE
                .intersects(MethodScope::THREAD.union(MethodScope::BOT)));
        }
        None
    }};
    ($($lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident;)*) => {
        fn all_tools() -> Vec<Tool> {
            [$(tools!(@tool $params, $scope)),*].into_iter().flatten().collect()
        }
    };
}

viz_protocol::operations!(flat_operations, tools);

/// The tools open to the agent `ctx` acts as: a thread's, and a bot's too in
/// its home.
fn tools(ctx: &CallCtx) -> impl Iterator<Item = Tool> {
    all_tools()
        .into_iter()
        .filter(|tool| tool.scope.intersects(ctx.scope))
}

/// One JSON-RPC message from the client.
#[derive(Debug, Deserialize)]
struct Message {
    /// Present on a request, absent on a notification.
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
}

/// Serves the MCP session `binding` presented on `stream` until the client
/// closes it. Each request runs on its own, so a long wait leaves the rest
/// answerable; a cancelled request's reply is dropped.
pub(crate) async fn serve<S>(
    server: Arc<Server>,
    binding: SegmentBinding,
    stream: S,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();
    let (finish, mut finished) = mpsc::unbounded_channel::<(String, Value)>();
    let mut running = JoinSet::new();
    let mut in_flight = HashMap::new();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let message = match serde_json::from_str::<Message>(&line) {
                    Ok(message) => message,
                    Err(error) => {
                        let failure = ToolFailure { code: -32700, message: error.to_string() };
                        write(&mut writer, &reply_failure(&Value::Null, &failure)).await?;
                        continue;
                    }
                };
                match (message.id, message.method.as_deref()) {
                    (Some(id), Some(method)) => {
                        let server = Arc::clone(&server);
                        let binding = binding.clone();
                        let finish = finish.clone();
                        let method = method.to_owned();
                        let key = id.to_string();
                        let task = running.spawn(async move {
                            let reply = match respond(&server, &binding, &method, message.params).await {
                                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                                Err(failure) => reply_failure(&id, &failure),
                            };
                            drop(finish.send((id.to_string(), reply)));
                        });
                        in_flight.insert(key, task);
                    }
                    (None, Some("notifications/cancelled")) => {
                        let cancelled = message.params.get("requestId").map(Value::to_string);
                        if let Some(task) = cancelled.and_then(|id| in_flight.remove(&id)) {
                            task.abort();
                        }
                    }
                    // Other notifications, and replies to requests this
                    // server never sends, need nothing.
                    _ => {}
                }
            }
            Some((id, reply)) = finished.recv() => {
                if in_flight.remove(&id).is_some() {
                    write(&mut writer, &reply).await?;
                }
            }
            Some(_) = running.join_next() => {}
        }
    }
    running.shutdown().await;
    Ok(())
}

async fn write<W: AsyncWrite + Unpin>(writer: &mut W, reply: &Value) -> std::io::Result<()> {
    let mut line = reply.to_string();
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

/// Answers the tool calls threads make over their ACP connections, each as
/// the segment it presents, until the server stops. A call its harness
/// cancels stops.
pub(crate) async fn host(server: Arc<Server>, mut calls: mpsc::UnboundedReceiver<ToolCall>) {
    let mut running = JoinSet::new();
    loop {
        tokio::select! {
            () = server.stop.cancelled() => break,
            call = calls.recv() => {
                let Some(ToolCall { message }) = call else { break };
                let server = Arc::clone(&server);
                running.spawn(async move {
                    let ToolMessage { binding, method, params, mut reply } = message;
                    tokio::select! {
                        result = respond(&server, &binding, &method, params) => {
                            drop(reply.send(result));
                        }
                        () = reply.closed() => {}
                    }
                });
            }
            Some(_) = running.join_next() => {}
        }
    }
    running.shutdown().await;
}

/// The outcome of MCP request `method` from the session `binding` names, as
/// its segment stands now.
async fn respond(
    server: &Server,
    binding: &SegmentBinding,
    method: &str,
    params: Value,
) -> Result<Value, ToolFailure> {
    let refused = |error: Error| ToolFailure {
        code: -32603,
        message: viz_rpc::report(&error),
    };
    let agent = server.workspace.agent(binding).await.map_err(refused)?;
    let base = agent.admit(Tenure::Segment).map_err(refused)?;
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            Ok(json!({
                "protocolVersion": asked.unwrap_or(PROTOCOL),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "viz", "version": env!("CARGO_PKG_VERSION") },
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            Ok(json!({ "tools": tools(&base).map(|tool| tool.describe()).collect::<Vec<_>>() }))
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(tool) = tools(&base).find(|tool| tool.name() == name) else {
                return Err(ToolFailure {
                    code: -32602,
                    message: format!("unknown tool {name:?}"),
                });
            };
            let ctx = agent.admit(tool.tenure()).map_err(refused)?;
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            // A tool's failure is its result, for the agent to read.
            Ok(match (tool.call)(server, &ctx, arguments).await {
                Ok(value) => json!({
                    "content": [{ "type": "text", "text": value.to_string() }],
                    "isError": false,
                }),
                Err(error) => json!({
                    "content": [{ "type": "text", "text": viz_rpc::report(&error) }],
                    "isError": true,
                }),
            })
        }
        // Over ACP a notification is a request too, with nothing to answer.
        notification if notification.starts_with("notifications/") => Ok(Value::Null),
        _ => Err(ToolFailure {
            code: -32601,
            message: "method not found".to_owned(),
        }),
    }
}

fn reply_failure(id: &Value, failure: &ToolFailure) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": failure.code, "message": failure.message },
    })
}
