//! RPC frames shared by control clients and environment peers.
//!
//! Each frame is one postcard value; the transport prefixes it with its length.
//! A client sends [`RequestFrame`]s, the first of which is the
//! [`crate::HELLO`] handshake, and the server answers each with a
//! [`ResponseFrame`] carrying the same id, interleaved with the subscription
//! [`Notification`]s it pushes. These envelopes and the leading `protocol`
//! field of the handshake are the only layout every protocol version shares,
//! so a version mismatch is always detected rather than misread.

use std::fmt;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{GitFailure, HelloError, Notification, WireBytes, decode, encode};

/// Numeric error code, preserving codes returned by a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ErrorCode(pub i32);

impl ErrorCode {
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

/// An error returned by a method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    /// Machine-readable detail, for the errors a caller acts on.
    pub data: Option<RpcErrorData>,
}

/// Machine-readable detail on an [`RpcError`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorData {
    /// Why the server refused the handshake.
    Hello(HelloError),
    /// Why a Git operation failed.
    Git(GitFailure),
}

/// One call from a client: `params` is the postcard encoding of the method's
/// params type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFrame {
    /// Correlates the response; unique among the connection's open calls.
    pub id: u64,
    /// The [`crate::Method::NAME`] called.
    pub method: String,
    pub params: WireBytes,
}

impl RequestFrame {
    /// Encodes a call to `method` with `params`.
    ///
    /// # Errors
    ///
    /// Returns an error when `params` cannot be encoded.
    pub fn new<P: Serialize + ?Sized>(
        id: u64,
        method: &str,
        params: &P,
    ) -> Result<Self, postcard::Error> {
        Ok(Self {
            id,
            method: method.to_owned(),
            params: WireBytes(encode(params)?),
        })
    }

    /// Decodes the params as `P`.
    ///
    /// # Errors
    ///
    /// Returns an error when the params are not one `P`.
    pub fn params<P: DeserializeOwned>(&self) -> Result<P, postcard::Error> {
        decode(&self.params.0)
    }
}

/// One frame from the server. The notification type is a parameter only so
/// the server can write changes it encoded once per commit
/// ([`crate::Encoded`]); everyone else reads the default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerFrame<N = Notification> {
    Response(ResponseFrame),
    Notification(N),
}

/// The reply to the [`RequestFrame`] with the same id: the postcard encoding
/// of the method's wire response, or why it failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseFrame {
    pub id: u64,
    pub result: Result<WireBytes, RpcError>,
}
