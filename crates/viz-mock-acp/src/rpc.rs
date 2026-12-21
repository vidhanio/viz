//! Schema-typed JSON-RPC 2.0 transport over stdio.

use std::{
    io::{self, BufRead as _, BufReader, Write as _},
    sync::Arc,
};

use agent_client_protocol_schema::{
    rpc::Notification,
    v1::{
        ClientNotification, Error, Request, RequestId, Response, SessionId, SessionNotification,
        SessionUpdate,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

/// JSON-RPC version marker.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum JsonRpcVersion {
    #[serde(rename = "2.0")]
    V2,
}

/// A request, response, or notification payload.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageBody {
    Request(Request<Value>),
    Response(Response<Value, Error>),
    Notification(Notification<Value>),
}

/// A JSON-RPC 2.0 envelope.
#[derive(Debug, Serialize, Deserialize)]
pub struct Envelope {
    jsonrpc: JsonRpcVersion,
    #[serde(flatten)]
    body: MessageBody,
}

impl Envelope {
    pub(crate) fn into_body(self) -> MessageBody {
        self.body
    }
}

/// Typed parameters for the ACP `$/cancel_request` extension notification.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelRequestParams {
    pub request_id: RequestId,
}

/// Result of waiting for a response that may race with cancellation.
#[derive(Debug)]
pub struct Awaited<T> {
    pub value: Option<T>,
    pub cancelled: bool,
}

/// Stdio JSON-RPC connection.
#[derive(Debug)]
pub struct Connection {
    reader: BufReader<io::Stdin>,
    writer: io::Stdout,
}

impl Connection {
    /// Opens a connection over process stdin and stdout.
    #[must_use]
    pub fn stdio() -> Self {
        Self {
            reader: BufReader::new(io::stdin()),
            writer: io::stdout(),
        }
    }

    /// Reads the next JSON-RPC message, or `None` on clean EOF.
    ///
    /// # Errors
    ///
    /// Returns an internal error when stdin fails or carries invalid JSON.
    pub fn read_message(&mut self) -> Result<Option<Envelope>, Error> {
        let mut line = String::new();
        loop {
            let read = self
                .reader
                .read_line(&mut line)
                .map_err(|error| Error::new(-32603, format!("read stdin: {error}")))?;
            if read == 0 {
                return Ok(None);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                line.clear();
                continue;
            }
            let envelope = serde_json::from_str(trimmed)
                .map_err(|error| Error::new(-32700, format!("parse message: {error}")))?;
            return Ok(Some(envelope));
        }
    }

    fn send(&mut self, body: MessageBody) -> Result<(), Error> {
        let envelope = Envelope {
            jsonrpc: JsonRpcVersion::V2,
            body,
        };
        let line = serde_json::to_string(&envelope)
            .map_err(|error| Error::new(-32603, format!("encode message: {error}")))?;
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .and_then(|()| self.writer.flush())
            .map_err(|error| Error::new(-32603, format!("write stdout: {error}")))
    }

    /// Sends a request.
    ///
    /// # Errors
    ///
    /// Returns an internal error if parameters cannot be encoded or stdout
    /// fails.
    pub fn send_request<P: Serialize>(
        &mut self,
        id: RequestId,
        method: &str,
        params: &P,
    ) -> Result<(), Error> {
        let params = to_value(params)?;
        self.send(MessageBody::Request(Request {
            id,
            method: Arc::from(method),
            params: Some(params),
        }))
    }

    /// Sends a notification.
    ///
    /// # Errors
    ///
    /// Returns an internal error if parameters cannot be encoded or stdout
    /// fails.
    pub fn send_notification<P: Serialize>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<(), Error> {
        let params = to_value(params)?;
        self.send(MessageBody::Notification(Notification {
            method: Arc::from(method),
            params: Some(params),
        }))
    }

    /// Sends a successful response result.
    ///
    /// # Errors
    ///
    /// Returns an internal error if the result cannot be encoded or stdout
    /// fails.
    pub fn send_result<R: Serialize>(&mut self, id: RequestId, result: &R) -> Result<(), Error> {
        let result = to_value(result)?;
        self.send(MessageBody::Response(Response::new(
            id,
            Ok::<Value, Error>(result),
        )))
    }

    /// Sends an error response.
    ///
    /// # Errors
    ///
    /// Returns an internal error if stdout fails.
    pub fn send_error(&mut self, id: RequestId, error: Error) -> Result<(), Error> {
        self.send(MessageBody::Response(Response::new(
            id,
            Err::<Value, Error>(error),
        )))
    }

    /// Sends one `session/update` notification.
    ///
    /// # Errors
    ///
    /// Returns an internal error if encoding or stdout fails.
    pub fn send_update(
        &mut self,
        session_id: &SessionId,
        update: SessionUpdate,
    ) -> Result<(), Error> {
        self.send_notification(
            "session/update",
            &SessionNotification::new(session_id.clone(), update),
        )
    }

    /// Waits for the response to request `expected`, recording cancellation
    /// notifications that arrive in the meantime.
    ///
    /// # Errors
    ///
    /// Returns an internal error when stdout/stdin fails or a response payload
    /// cannot be decoded.
    pub fn wait_response<T: DeserializeOwned>(
        &mut self,
        expected: &RequestId,
    ) -> Result<Awaited<T>, Error> {
        let mut cancelled = false;
        loop {
            let Some(envelope) = self.read_message()? else {
                return Ok(Awaited {
                    value: None,
                    cancelled,
                });
            };
            match envelope.into_body() {
                MessageBody::Notification(notification) => {
                    if is_cancel(&notification) {
                        cancelled = true;
                    }
                }
                MessageBody::Response(Response::Result { id, result }) if id == *expected => {
                    let value = serde_json::from_value(result)
                        .map_err(|error| Error::new(-32603, format!("decode response: {error}")))?;
                    return Ok(Awaited {
                        value: Some(value),
                        cancelled,
                    });
                }
                MessageBody::Response(Response::Error { id, .. }) if id == *expected => {
                    return Ok(Awaited {
                        value: None,
                        cancelled,
                    });
                }
                MessageBody::Response(_) | MessageBody::Request(_) => {}
            }
        }
    }

    /// Waits until the client sends a `session/cancel` notification.
    ///
    /// Returns `true` once cancellation arrives, or `false` on EOF.
    ///
    /// # Errors
    ///
    /// Returns an internal error when reading stdin fails.
    pub fn wait_cancel(&mut self) -> Result<bool, Error> {
        loop {
            let Some(envelope) = self.read_message()? else {
                return Ok(false);
            };
            if let MessageBody::Notification(notification) = envelope.into_body()
                && is_cancel(&notification)
            {
                return Ok(true);
            }
        }
    }
}

fn is_cancel(notification: &Notification<Value>) -> bool {
    let params = notification.params.clone().unwrap_or(Value::Null);
    matches!(
        ClientNotification::from_method_and_params(&notification.method, &params),
        Ok(ClientNotification::CancelNotification(_))
    )
}

fn to_value<T: Serialize>(value: T) -> Result<Value, Error> {
    serde_json::to_value(value)
        .map_err(|error| Error::new(-32603, format!("encode payload: {error}")))
}

#[cfg(test)]
mod tests {
    use agent_client_protocol_schema::v1::AgentCapabilities;
    use serde_json::json;

    use super::*;

    #[test]
    fn envelope_round_trips_requests_responses_and_notifications() {
        let request = Envelope {
            jsonrpc: JsonRpcVersion::V2,
            body: MessageBody::Request(Request {
                id: RequestId::Number(1),
                method: Arc::from("initialize"),
                params: Some(json!({"protocolVersion": 1})),
            }),
        };
        let encoded = serde_json::to_value(&request).expect("encode request");
        assert_eq!(encoded["jsonrpc"], json!("2.0"));
        assert_eq!(encoded["method"], json!("initialize"));
        let decoded: Envelope = serde_json::from_value(encoded).expect("decode request envelope");
        assert!(matches!(
            decoded.into_body(),
            MessageBody::Request(Request { id: RequestId::Number(1), method, .. })
                if &*method == "initialize"
        ));

        let response = Envelope {
            jsonrpc: JsonRpcVersion::V2,
            body: MessageBody::Response(Response::new(
                RequestId::Str("q".to_owned()),
                Ok::<Value, Error>(json!({"ok": true})),
            )),
        };
        let encoded = serde_json::to_value(&response).expect("encode response");
        assert_eq!(encoded["id"], json!("q"));
        assert_eq!(encoded["result"], json!({"ok": true}));
        let decoded: Envelope = serde_json::from_value(encoded).expect("decode response envelope");
        assert!(matches!(
            decoded.into_body(),
            MessageBody::Response(Response::Result { id: RequestId::Str(id), .. })
                if id == "q"
        ));

        let notification = Envelope {
            jsonrpc: JsonRpcVersion::V2,
            body: MessageBody::Notification(Notification {
                method: Arc::from("session/cancel"),
                params: Some(json!({"sessionId": "s"})),
            }),
        };
        let encoded = serde_json::to_value(&notification).expect("encode notification");
        let decoded: Envelope =
            serde_json::from_value(encoded).expect("decode notification envelope");
        let MessageBody::Notification(notification) = decoded.into_body() else {
            panic!("expected a notification");
        };
        assert!(is_cancel(&notification));
    }

    #[test]
    fn response_payloads_use_schema_types() {
        let response = agent_client_protocol_schema::v1::InitializeResponse::new(
            agent_client_protocol_schema::ProtocolVersion::V1,
        )
        .agent_capabilities(AgentCapabilities::new());
        let value = serde_json::to_value(response).expect("encode initialize response");
        assert_eq!(value["protocolVersion"], json!(1));
    }
}
