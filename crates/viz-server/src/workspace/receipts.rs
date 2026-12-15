//! Keyed launches and sends, decided once per caller-scoped key.
//!
//! A caller that may retry a launch or send names it with a request ID. The
//! transaction accepting it records the key, the command, a canonical digest
//! of what it asked for, and what it produced, so a retry replays that result
//! and reuse of the key for a different request is refused. A delegating
//! parent that lost the reply can instead cancel the key: if nothing was
//! accepted under it yet, the cancellation is recorded in its place and the
//! request, whenever it arrives, is refused.
//!
//! Receipts are never cascaded when the thread they name is deleted, and are
//! pruned after 14 days.

use std::collections::BTreeMap;

use sha2::{Digest as _, Sha256};
use sqlx::SqliteConnection;
use viz_protocol::{
    IdempotencyKey, LaunchThread, Launched, OptionValue, Placement, Prompt, RunId, SendInput, Sent,
    ThreadId,
};

use crate::{error::Error, rpc::CallCtx};

/// How long a receipt remains available for replay: 14 days in milliseconds.
pub(super) const RETENTION_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// Caller-scoped idempotency key.
#[derive(Debug, Clone)]
pub(super) struct RequestKey {
    namespace: String,
    id: IdempotencyKey,
}

impl RequestKey {
    pub(super) fn from_ctx(ctx: &CallCtx, id: IdempotencyKey) -> Self {
        Self {
            namespace: ctx.request_namespace(),
            id,
        }
    }
}

/// The command a receipt records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Launch,
    Send,
}

impl Command {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Send => "send",
        }
    }

    fn parse(text: &str) -> Result<Self, Error> {
        match text {
            "launch" => Ok(Self::Launch),
            "send" => Ok(Self::Send),
            other => Err(Error::corrupt(format_args!(
                "unknown receipt command {other}"
            ))),
        }
    }
}

/// The canonical domain of a keyed launch: every field the request asks for,
/// independent of its wire encoding and its request ID.
#[derive(serde::Serialize)]
struct LaunchDomain<'a> {
    parent: Option<ThreadId>,
    child: Option<ThreadId>,
    title: Option<&'a str>,
    prompt: Option<&'a Prompt>,
    placement: &'a Placement,
    worktree: Option<&'a viz_protocol::WorktreeTarget>,
    harness: Option<&'a str>,
    model: Option<&'a str>,
    thinking: Option<&'a str>,
    options: &'a BTreeMap<String, OptionValue>,
    additional_directories: &'a [String],
}

/// The canonical domain of a keyed send.
#[derive(serde::Serialize)]
struct SendDomain<'a> {
    thread: ThreadId,
    prompt: Option<&'a Prompt>,
}

/// Hashes a command and its canonical domain struct.
fn digest(domain: &impl serde::Serialize, command: Command) -> Result<[u8; 32], Error> {
    let mut hasher = Sha256::new();
    hasher.update(command.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(serde_json::to_vec(domain)?);
    Ok(hasher.finalize().into())
}

/// A request its caller may key for retry, and the receipt a retry replays
/// once one is accepted.
pub(super) trait Keyed: Sync {
    /// The command recorded on this kind's receipts.
    const COMMAND: Command;
    type Receipt: Send;

    /// This kind's result, when `receipt` was recorded for this kind.
    fn replay(&self, receipt: Receipt) -> Option<Self::Receipt>;

    /// `receipt` as it is recorded.
    fn record(&self, receipt: Self::Receipt) -> Receipt;
}

/// A keyed `thread.launch`.
pub(super) struct Launch;

impl Keyed for Launch {
    type Receipt = Launched;

    const COMMAND: Command = Command::Launch;

    fn replay(&self, receipt: Receipt) -> Option<Launched> {
        match receipt {
            Receipt::Launched(launched) => Some(launched),
            Receipt::Sent { .. } => None,
        }
    }

    fn record(&self, receipt: Launched) -> Receipt {
        Receipt::Launched(receipt)
    }
}

/// A keyed `thread.send` to `thread`.
pub(super) struct SendTo {
    pub(super) thread: ThreadId,
}

impl Keyed for SendTo {
    type Receipt = Sent;

    const COMMAND: Command = Command::Send;

    fn replay(&self, receipt: Receipt) -> Option<Sent> {
        match receipt {
            Receipt::Sent { thread, run } if thread == self.thread => Some(Sent { run }),
            Receipt::Sent { .. } | Receipt::Launched(_) => None,
        }
    }

    fn record(&self, receipt: Sent) -> Receipt {
        Receipt::Sent {
            thread: self.thread,
            run: receipt.run,
        }
    }
}

/// What an accepted keyed command produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Receipt {
    /// A launch, and the run its prompt queued if it had one.
    Launched(Launched),
    /// A send, which always queues a run.
    Sent { thread: ThreadId, run: RunId },
}

impl Receipt {
    /// The command and result stored for this receipt.
    const fn stored(self) -> (Command, StoredResult) {
        match self {
            Self::Launched(Launched { thread, run }) => {
                (Command::Launch, StoredResult { thread, run })
            }
            Self::Sent { thread, run } => (
                Command::Send,
                StoredResult {
                    thread,
                    run: Some(run),
                },
            ),
        }
    }

    /// The receipt as a cancellation reports it: the thread, and the run to
    /// stop.
    pub(super) const fn launched(self) -> Launched {
        match self {
            Self::Launched(launched) => launched,
            Self::Sent { thread, run } => Launched {
                thread,
                run: Some(run),
            },
        }
    }
}

/// The thread and run an accepted command produced, as `result_json` stores
/// them.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredResult {
    thread: ThreadId,
    run: Option<RunId>,
}

impl StoredResult {
    fn decode(result_json: &str) -> Result<Self, Error> {
        serde_json::from_str(result_json).map_err(Error::corrupt)
    }
}

/// A launch or send its caller keyed for retry: the key and a canonical
/// digest of everything the request asked for.
pub(super) struct KeyedRequest<K> {
    keyed: K,
    key: RequestKey,
    digest: [u8; 32],
}

impl KeyedRequest<Launch> {
    /// Keys `args` for retry.
    pub(super) fn launch(key: RequestKey, args: &LaunchThread) -> Result<Self, Error> {
        let domain = LaunchDomain {
            parent: args.identity.parent(),
            child: args.identity.preallocated(),
            title: args.title.as_deref(),
            prompt: args.prompt.as_ref(),
            placement: &args.placement,
            worktree: args.worktree.as_ref(),
            harness: args.harness.as_deref(),
            model: args.model.as_deref(),
            thinking: args.thinking.as_deref(),
            options: &args.options,
            additional_directories: &args.additional_directories,
        };
        Ok(Self {
            keyed: Launch,
            key,
            digest: digest(&domain, Command::Launch)?,
        })
    }
}

impl KeyedRequest<SendTo> {
    /// Keys `args` for retry.
    pub(super) fn send(key: RequestKey, args: &SendInput) -> Result<Self, Error> {
        let domain = SendDomain {
            thread: args.thread,
            prompt: args.prompt.as_ref(),
        };
        Ok(Self {
            keyed: SendTo {
                thread: args.thread,
            },
            key,
            digest: digest(&domain, Command::Send)?,
        })
    }
}

impl<K: Keyed> KeyedRequest<K> {
    /// What an earlier request under this key produced, if one was accepted.
    ///
    /// # Errors
    ///
    /// Refuses a key that was cancelled, or used for a different command or
    /// request.
    pub(super) async fn accepted(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<Option<K::Receipt>, Error> {
        let Some(decided) = Decided::read(db, &self.key).await? else {
            return Ok(None);
        };
        let reused = || Error::invalid("this request_id was already used for a different request");
        match decided {
            Decided::Cancelled => Err(Error::invalid("this delivery was cancelled")),
            Decided::Accepted {
                command,
                digest,
                receipt,
            } => {
                if command != K::COMMAND || digest != self.digest {
                    return Err(reused());
                }
                self.keyed.replay(receipt).map(Some).ok_or_else(reused)
            }
        }
    }

    /// Records that this request was accepted and produced `receipt`. Call in
    /// the accepting transaction, after [`KeyedRequest::accepted`] found
    /// nothing.
    pub(super) async fn accept(
        &self,
        db: &mut SqliteConnection,
        receipt: K::Receipt,
    ) -> Result<(), Error> {
        let (command, result) = self.keyed.record(receipt).stored();
        let result_json = serde_json::to_string(&result)?;
        let namespace = self.key.namespace.as_str();
        let key = self.key.id.as_str();
        let digest = self.digest.as_slice();
        let created_at = super::now();
        sqlx::query!(
            "INSERT INTO receipts (namespace, key, digest, command, result_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            namespace,
            key,
            digest,
            command.as_str(),
            result_json,
            created_at,
        )
        .execute(db)
        .await?;
        Ok(())
    }
}

/// How a cancellation of a keyed request was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cancellation {
    /// Nothing was accepted under the key, and nothing ever will be.
    Fenced,
    /// A request was accepted first and produced this.
    Accepted(Receipt),
}

/// Decides the request keyed `key` as cancelled unless one was already
/// accepted.
pub(super) async fn cancel(
    db: &mut SqliteConnection,
    key: &RequestKey,
) -> Result<Cancellation, Error> {
    match Decided::read(db, key).await? {
        Some(Decided::Accepted { receipt, .. }) => return Ok(Cancellation::Accepted(receipt)),
        Some(Decided::Cancelled) => return Ok(Cancellation::Fenced),
        None => {}
    }
    let namespace = key.namespace.as_str();
    let key_text = key.id.as_str();
    let created_at = super::now();
    sqlx::query!(
        "INSERT INTO receipts (namespace, key, command, result_json, created_at)
         VALUES (?1, ?2, 'cancelled', 'null', ?3)",
        namespace,
        key_text,
        created_at,
    )
    .execute(db)
    .await?;
    Ok(Cancellation::Fenced)
}

/// A key's recorded decision.
enum Decided {
    Accepted {
        command: Command,
        digest: [u8; 32],
        receipt: Receipt,
    },
    Cancelled,
}

impl Decided {
    async fn read(db: &mut SqliteConnection, key: &RequestKey) -> Result<Option<Self>, Error> {
        let namespace = key.namespace.as_str();
        let key_text = key.id.as_str();
        let row = sqlx::query!(
            "SELECT digest, command, result_json FROM receipts
             WHERE namespace = ?1 AND key = ?2",
            namespace,
            key_text,
        )
        .fetch_optional(db)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        match row.command.as_str() {
            "cancelled" => {
                if row.digest.is_some() || row.result_json != "null" {
                    return Err(Error::corrupt(
                        "a cancelled receipt stores a digest or result",
                    ));
                }
                Ok(Some(Self::Cancelled))
            }
            command_text => {
                let command = Command::parse(command_text)?;
                let digest = stored_digest(row.digest)?;
                let result = StoredResult::decode(&row.result_json)?;
                let receipt = match (command, result.run) {
                    (Command::Launch, run) => Receipt::Launched(Launched {
                        thread: result.thread,
                        run,
                    }),
                    (Command::Send, Some(run)) => Receipt::Sent {
                        thread: result.thread,
                        run,
                    },
                    (Command::Send, None) => {
                        return Err(Error::corrupt("a sent receipt has no run"));
                    }
                };
                Ok(Some(Self::Accepted {
                    command,
                    digest,
                    receipt,
                }))
            }
        }
    }
}

fn stored_digest(digest: Option<Vec<u8>>) -> Result<[u8; 32], Error> {
    let digest = digest.ok_or_else(|| Error::corrupt("an accepted receipt has no digest"))?;
    <[u8; 32]>::try_from(digest.as_slice())
        .map_err(|error| Error::corrupt(format_args!("a receipt digest is invalid: {error}")))
}
