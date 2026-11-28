//! Server-to-server methods for durable delegation. These procedures require
//! peer authentication and are excluded from the client method schema.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Method, MethodScope, Placement, Run, RunId, TaskId, ThreadId, private};

/// A method restricted to configured peers.
pub trait PeerMethod: Method + DeserializeOwned + Send {
    /// Methods carrying an environment ID bind it to the authenticated sender.
    fn source(&self) -> Option<&str> {
        None
    }
}

/// Content-addressed attachment reference pushed to a peer via
/// the content WebSocket before `task.receive`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PeerAttachment {
    #[serde(flatten)]
    pub reference: crate::BlobRef,
    /// Decoded byte length.
    pub size: u64,
}

/// An offer may be retried with the same environment and task key.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiveTask {
    pub task: TaskId,
    pub origin_environment: String,
    pub parent: ThreadId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
    /// The child thread's title, when the parent named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub text: String,
    #[serde(flatten)]
    pub target: Placement,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<PeerAttachment>,
}

/// The durable recipient thread and run allocated for an offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Received {
    pub thread: ThreadId,
    pub run: RunId,
}

impl PeerMethod for ReceiveTask {
    fn source(&self) -> Option<&str> {
        Some(&self.origin_environment)
    }
}

/// Retract an offer, or return its receipt when it has already been admitted.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetractTask {
    pub origin_environment: String,
    pub task: TaskId,
}

impl PeerMethod for RetractTask {
    fn source(&self) -> Option<&str> {
        Some(&self.origin_environment)
    }
}

/// Query the assigned run and optionally durably stop its family.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProgressRequest {
    pub thread: ThreadId,
    pub run: RunId,
    #[serde(default)]
    pub cancel: bool,
    /// Optional long-poll duration in milliseconds before returning an open
    /// run; the receiver caps this window and returns earlier if the run
    /// advances, settles, or is cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

impl PeerMethod for ProgressRequest {}

/// The aggregate outcome of the root and its descendant wakes.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressResult {
    #[serde(deserialize_with = "required_option")]
    pub run: Option<Run>,
}

fn required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

/// A settled continuation identified by its child environment and run.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FollowUp {
    pub source: String,
    pub task: TaskId,
    pub thread: ThreadId,
    pub run: RunId,
    pub text: String,
}

impl PeerMethod for FollowUp {
    fn source(&self) -> Option<&str> {
        Some(&self.source)
    }
}

macro_rules! peer_methods {
    ($($params:ty => $name:literal, $response:ty;)*) => {
        $(
            impl private::Sealed for $params {}
            impl Method for $params {
                const NAME: &'static str = $name;
                const SCOPE: MethodScope = MethodScope::PEER_DELEGATION;
                type Response = $response;
                type WireResponse = $response;
                fn response_value(response: Self::WireResponse) -> Self::Response {
                    response
                }
            }
        )*
    };
}

peer_methods! {
    ReceiveTask => "task.receive", Received;
    RetractTask => "task.retract", Option<Received>;
    ProgressRequest => "task.progress", ProgressResult;
    FollowUp => "task.follow_up", bool;
}
