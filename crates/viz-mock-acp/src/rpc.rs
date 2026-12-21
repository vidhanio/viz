//! Schema-typed JSON-RPC 2.0 transport over stdio.

use std::{
    collections::VecDeque,
    io::{self, BufRead as _, BufReader, Write as _},
    sync::Arc,
    time::Duration,
};

use agent_client_protocol_schema::{
    rpc::Notification,
    v1::{
        ClientNotification, Error, Request, RequestId, Response, SessionId, SessionNotification,
        SessionUpdate,
    },
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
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

/// Result of polling stdin while waiting for a filesystem gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    /// One inbound message was read and queued.
    Message,
    /// A `session/cancel` notification for the active session arrived.
    Cancelled,
    /// The poll timed out without input.
    Timeout,
    /// Stdin reached EOF.
    Eof,
}

/// Result of waiting for a response that may race with cancellation.
#[derive(Debug)]
pub struct Awaited<T> {
    pub value: Option<T>,
    pub cancelled: bool,
}

/// Stdio JSON-RPC connection with buffered requests for the main loop.
#[derive(Debug)]
pub struct Connection {
    reader: BufReader<io::Stdin>,
    writer: io::Stdout,
    deferred: VecDeque<MessageBody>,
    queued_requests: VecDeque<Request<Value>>,
    eof: bool,
}

impl Connection {
    /// Opens a connection over process stdin and stdout.
    #[must_use]
    pub fn stdio() -> Self {
        Self {
            reader: BufReader::new(io::stdin()),
            writer: io::stdout(),
            deferred: VecDeque::new(),
            queued_requests: VecDeque::new(),
            eof: false,
        }
    }

    fn read_line_message(&mut self) -> Result<Option<MessageBody>, Error> {
        if self.eof {
            return Ok(None);
        }
        let mut line = String::new();
        loop {
            let read = self
                .reader
                .read_line(&mut line)
                .map_err(|error| Error::new(-32603, format!("read stdin: {error}")))?;
            if read == 0 {
                self.eof = true;
                return Ok(None);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                line.clear();
                continue;
            }
            let envelope: Envelope = serde_json::from_str(trimmed)
                .map_err(|error| Error::new(-32700, format!("parse message: {error}")))?;
            return Ok(Some(envelope.into_body()));
        }
    }

    fn poll_next(&mut self, timeout: Duration) -> Result<Polled, Error> {
        if self.eof {
            return Ok(Polled::Eof);
        }
        if self.reader.buffer().is_empty() {
            let stdin = io::stdin();
            let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
            let timespec = Timespec {
                tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: i64::from(timeout.subsec_nanos()),
            };
            loop {
                match poll(&mut fds, Some(&timespec)) {
                    Ok(0) => return Ok(Polled::Timeout),
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => {}
                    Err(error) => {
                        return Err(Error::new(-32603, format!("poll stdin: {error}")));
                    }
                }
            }
        }
        let Some(body) = self.read_line_message()? else {
            return Ok(Polled::Eof);
        };
        Ok(Polled::Message(body))
    }

    pub fn next_waiter_message(&mut self) -> Result<Option<MessageBody>, Error> {
        loop {
            if let Some(body) = self.deferred.pop_front() {
                return Ok(Some(body));
            }
            let Some(body) = self.read_line_message()? else {
                return Ok(None);
            };
            match body {
                MessageBody::Request(request) => self.queued_requests.push_back(request),
                MessageBody::Response(response) => {
                    return Ok(Some(MessageBody::Response(response)));
                }
                MessageBody::Notification(notification) => {
                    return Ok(Some(MessageBody::Notification(notification)));
                }
            }
        }
    }

    /// Returns the next request for the main loop, draining buffered requests
    /// before reading stdin.
    ///
    /// # Errors
    ///
    /// Returns an internal error when stdin fails or carries invalid JSON.
    pub fn next_request(&mut self) -> Result<Option<Request<Value>>, Error> {
        loop {
            if let Some(request) = self.queued_requests.pop_front() {
                return Ok(Some(request));
            }
            if self.deferred.pop_front().is_some() {
                continue;
            }
            let Some(body) = self.read_line_message()? else {
                return Ok(None);
            };
            match body {
                MessageBody::Request(request) => return Ok(Some(request)),
                MessageBody::Response(_) | MessageBody::Notification(_) => {}
            }
        }
    }

    /// Polls stdin for up to `timeout`, queueing requests and surfacing a
    /// matching `session/cancel` immediately.
    ///
    /// # Errors
    ///
    /// Returns an internal error when stdin fails or carries invalid JSON.
    pub fn poll_message(
        &mut self,
        timeout: Duration,
        session: &SessionId,
    ) -> Result<PollOutcome, Error> {
        match self.poll_next(timeout)? {
            Polled::Timeout => Ok(PollOutcome::Timeout),
            Polled::Eof => Ok(PollOutcome::Eof),
            Polled::Message(body) => match body {
                MessageBody::Request(request) => {
                    self.queued_requests.push_back(request);
                    Ok(PollOutcome::Message)
                }
                MessageBody::Response(response) => {
                    self.deferred.push_back(MessageBody::Response(response));
                    Ok(PollOutcome::Message)
                }
                MessageBody::Notification(notification) => {
                    if let Some(cancel) = cancellation_session(&notification) {
                        if &cancel == session {
                            Ok(PollOutcome::Cancelled)
                        } else {
                            Ok(PollOutcome::Message)
                        }
                    } else {
                        self.deferred
                            .push_back(MessageBody::Notification(notification));
                        Ok(PollOutcome::Message)
                    }
                }
            },
        }
    }

    /// Polls stdin for up to `timeout`, ignoring cancellation notifications
    /// while still queueing unrelated requests.
    ///
    /// # Errors
    ///
    /// Returns an internal error when stdin fails or carries invalid JSON.
    pub fn poll_ignoring_cancel(&mut self, timeout: Duration) -> Result<PollOutcome, Error> {
        match self.poll_next(timeout)? {
            Polled::Timeout => Ok(PollOutcome::Timeout),
            Polled::Eof => Ok(PollOutcome::Eof),
            Polled::Message(MessageBody::Request(request)) => {
                self.queued_requests.push_back(request);
                Ok(PollOutcome::Message)
            }
            Polled::Message(MessageBody::Response(_) | MessageBody::Notification(_)) => {
                Ok(PollOutcome::Message)
            }
        }
    }

    fn send(&mut self, body: MessageBody) -> Result<(), Error> {
        let envelope = Envelope {
            jsonrpc: JsonRpcVersion::V2,
            body,
        };
        let mut line = serde_json::to_string(&envelope)
            .map_err(|error| Error::new(-32603, format!("encode message: {error}")))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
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

    /// Waits for the response to request `expected`, stopping immediately as
    /// cancelled when a matching `session/cancel` arrives in the meantime.
    ///
    /// Unrelated requests are queued for the main loop instead of being
    /// discarded.
    ///
    /// # Errors
    ///
    /// Returns an internal error when stdout/stdin fails or a response payload
    /// cannot be decoded.
    pub fn wait_response<T: DeserializeOwned>(
        &mut self,
        expected: &RequestId,
        session: &SessionId,
    ) -> Result<Awaited<T>, Error> {
        loop {
            let Some(body) = self.next_waiter_message()? else {
                return Ok(Awaited {
                    value: None,
                    cancelled: false,
                });
            };
            match body {
                MessageBody::Notification(notification) => {
                    if is_cancel_for(&notification, session) {
                        return Ok(Awaited {
                            value: None,
                            cancelled: true,
                        });
                    }
                }
                MessageBody::Response(Response::Result { id, result }) if id == *expected => {
                    let value = serde_json::from_value(result)
                        .map_err(|error| Error::new(-32603, format!("decode response: {error}")))?;
                    return Ok(Awaited {
                        value: Some(value),
                        cancelled: false,
                    });
                }
                MessageBody::Response(Response::Error { id, .. }) if id == *expected => {
                    return Ok(Awaited {
                        value: None,
                        cancelled: false,
                    });
                }
                MessageBody::Response(_) | MessageBody::Request(_) => {}
            }
        }
    }

    /// Waits until the client sends a `session/cancel` notification for
    /// `session`.
    ///
    /// Returns `true` once cancellation arrives, or `false` on EOF.
    ///
    /// # Errors
    ///
    /// Returns an internal error when reading stdin fails.
    pub fn wait_cancel(&mut self, session: &SessionId) -> Result<bool, Error> {
        loop {
            let Some(body) = self.next_waiter_message()? else {
                return Ok(false);
            };
            if let MessageBody::Notification(notification) = body
                && is_cancel_for(&notification, session)
            {
                return Ok(true);
            }
        }
    }

    /// Counts `session/cancel` notifications until stdin is quiet for
    /// `quiet`, so duplicate cancels are observable.
    ///
    /// # Errors
    ///
    /// Returns an internal error when stdin fails or carries invalid JSON.
    pub fn count_cancels_until_quiet(
        &mut self,
        session: &SessionId,
        quiet: Duration,
    ) -> Result<u64, Error> {
        let mut count = 0;
        loop {
            let wait = if count == 0 {
                Duration::from_secs(5)
            } else {
                quiet
            };
            match self.poll_message(wait, session)? {
                PollOutcome::Cancelled => count += 1,
                PollOutcome::Timeout | PollOutcome::Eof => return Ok(count),
                PollOutcome::Message => {}
            }
        }
    }
}

/// Returns whether `notification` cancels operations for `session`.
#[must_use]
pub fn is_cancel_for(notification: &Notification<Value>, session: &SessionId) -> bool {
    cancellation_session(notification).is_some_and(|target| &target == session)
}

fn cancellation_session(notification: &Notification<Value>) -> Option<SessionId> {
    let params = notification.params.clone()?;
    match ClientNotification::from_method_and_params(&notification.method, &params) {
        Ok(ClientNotification::CancelNotification(cancel)) => Some(cancel.session_id),
        _ => None,
    }
}

enum Polled {
    Message(MessageBody),
    Timeout,
    Eof,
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
        assert!(is_cancel_for(&notification, &SessionId::new("s")));
    }

    #[test]
    fn cancellation_matches_only_its_session() {
        let notification = Notification {
            method: Arc::from("session/cancel"),
            params: Some(json!({"sessionId": "active"})),
        };
        assert!(is_cancel_for(&notification, &SessionId::new("active")));
        assert!(!is_cancel_for(&notification, &SessionId::new("other")));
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
