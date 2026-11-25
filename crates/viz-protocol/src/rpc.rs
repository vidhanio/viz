//! JSON-RPC envelopes shared by control clients and environment peers.

use std::fmt;

pub use jsonrpsee_types::{Id, Request as IncomingRequest, TwoPointZero};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

/// Numeric error code, preserving codes returned by a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct ErrorCode(pub i32);

impl ErrorCode {
    pub const CONFLICT: Self = Self(-32004);
    pub const HELLO_REQUIRED: Self = Self(-32000);
    pub const INTERNAL: Self = Self(-32603);
    pub const INVALID_PARAMS: Self = Self(-32602);
    pub const INVALID_REQUEST: Self = Self(-32600);
    pub const METHOD_NOT_FOUND: Self = Self(-32601);
    pub const NOT_FOUND: Self = Self(-32001);
    pub const PARSE_ERROR: Self = Self(-32700);
    pub const UNAUTHORIZED: Self = Self(-32003);
    pub const UNAVAILABLE: Self = Self(-32002);
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// An error returned by a JSON-RPC method.
#[derive(Debug, Deserialize, Serialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// A JSON-RPC call with typed parameters.
#[derive(Debug, Serialize)]
pub struct Request<'a, P> {
    jsonrpc: TwoPointZero,
    id: Id<'a>,
    method: &'static str,
    params: &'a P,
}

impl<'a, P> Request<'a, P> {
    /// Wraps parameters for a call with the supplied correlation ID.
    pub const fn new(id: Id<'a>, method: &'static str, params: &'a P) -> Self {
        Self {
            jsonrpc: TwoPointZero,
            id,
            method,
            params,
        }
    }
}

/// A response with exactly one successful result or error.
#[derive(Debug, Serialize)]
pub struct Response<'a, R> {
    jsonrpc: TwoPointZero,
    pub id: Id<'a>,
    #[serde(flatten)]
    pub payload: Payload<R>,
}

/// A successful result can itself be JSON null.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Payload<R> {
    Result { result: R },
    Error { error: RpcError },
}

impl<R> Payload<R> {
    /// Returns the method result or the remote error.
    ///
    /// # Errors
    /// Returns the RPC error supplied by the server.
    pub fn into_result(self) -> Result<R, RpcError> {
        match self {
            Self::Result { result } => Ok(result),
            Self::Error { error } => Err(error),
        }
    }
}

impl<'a, R> Response<'a, R> {
    /// Wraps the result of a request for transmission.
    pub fn new(id: Id<'a>, result: Result<R, RpcError>) -> Self {
        let payload = match result {
            Ok(result) => Payload::Result { result },
            Err(error) => Payload::Error { error },
        };
        Self {
            jsonrpc: TwoPointZero,
            id,
            payload,
        }
    }
}

impl<'de, R: Deserialize<'de>> Deserialize<'de> for Response<'_, R> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(bound(deserialize = "R: Deserialize<'de>"))]
        struct Fields<R> {
            jsonrpc: TwoPointZero,
            #[serde(deserialize_with = "owned_id")]
            id: Id<'static>,
            #[serde(default, deserialize_with = "present")]
            result: Option<R>,
            #[serde(default, deserialize_with = "present")]
            error: Option<RpcError>,
        }

        fn owned_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Id<'static>, D::Error> {
            Id::deserialize(deserializer).map(Id::into_owned)
        }

        fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
            deserializer: D,
        ) -> Result<Option<T>, D::Error> {
            T::deserialize(deserializer).map(Some)
        }

        let Fields {
            jsonrpc,
            id,
            result,
            error,
        } = Fields::deserialize(deserializer)?;
        let payload = match (result, error) {
            (Some(result), None) => Payload::Result { result },
            (None, Some(error)) => Payload::Error { error },
            _ => {
                return Err(de::Error::custom(
                    "response must contain exactly one of result and error",
                ));
            }
        };
        Ok(Self {
            jsonrpc,
            id,
            payload,
        })
    }
}
