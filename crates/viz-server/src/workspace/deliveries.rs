//! Keyed launches and sends, decided once per caller-scoped key.
//!
//! A caller that may retry a launch or send names it with a request ID. The
//! transaction accepting it records the key, a digest of what it asked for,
//! and what it produced, so a retry replays that result and reuse of the key
//! for a different request is refused. A delegating parent that lost the
//! reply can instead cancel the key: if nothing was accepted under it yet,
//! the cancellation is recorded in its place and the delivery, whenever it
//! arrives, is refused.

use sha2::{Digest as _, Sha256};
use sqlx::SqliteConnection;
use viz_protocol::{IdempotencyKey, Launched, RunId, Sent, ThreadId};

use super::StoredId;
use crate::{error::Error, rpc::CallCtx};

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

/// A request its caller may key for retry, and the receipt a retry
/// replays once one is accepted.
pub(super) trait Keyed: Sync {
    /// Separates this kind's digests from another kind's.
    const NAME: &'static str;
    type Receipt: Send;

    /// This kind's receipt, when `receipt` was recorded for this kind.
    fn replay(&self, receipt: Receipt) -> Option<Self::Receipt>;

    /// `receipt` as it is recorded.
    fn record(&self, receipt: Self::Receipt) -> Receipt;
}

/// A keyed `thread.launch`.
pub(super) struct Launch;

impl Keyed for Launch {
    type Receipt = Launched;

    const NAME: &'static str = "launch";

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

    const NAME: &'static str = "send";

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

/// What an accepted delivery produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Receipt {
    /// A launch, and the run its prompt queued if it had one.
    Launched(Launched),
    /// A send, which always queues a run.
    Sent { thread: ThreadId, run: RunId },
}

impl Receipt {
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

/// A launch or send its caller keyed for retry: the key and a digest of
/// everything the request asked for.
pub(super) struct Delivery<K> {
    keyed: K,
    key: RequestKey,
    digest: [u8; 32],
}

impl<K: Keyed> Delivery<K> {
    /// Keys `request`. The digest covers what it asks for; a request ID it
    /// carries is the key's own, the same on every retry.
    pub(super) fn new(
        keyed: K,
        key: RequestKey,
        request: &impl serde::Serialize,
    ) -> Result<Self, Error> {
        let mut hasher = Sha256::new();
        hasher.update(K::NAME);
        hasher.update([0]);
        hasher.update(viz_protocol::encode(request).map_err(Error::Encode)?);
        Ok(Self {
            keyed,
            key,
            digest: hasher.finalize().into(),
        })
    }

    /// What an earlier delivery under this key produced, if one was
    /// accepted.
    ///
    /// # Errors
    ///
    /// Refuses a key that was cancelled or used for a different request.
    pub(super) async fn accepted(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<Option<K::Receipt>, Error> {
        let Some(decided) = Decided::read(db, &self.key).await? else {
            return Ok(None);
        };
        let reused = || Error::invalid("this request_id was already used for a different request");
        match decided {
            Decided::Accepted { digest, .. } if digest != self.digest => Err(reused()),
            Decided::Accepted { receipt, .. } => {
                self.keyed.replay(receipt).map(Some).ok_or_else(reused)
            }
            Decided::Cancelled => Err(Error::invalid("this delivery was cancelled")),
        }
    }

    /// Records that this delivery was accepted and produced `receipt`. Call
    /// in the accepting transaction, after [`Delivery::accepted`] found
    /// nothing.
    pub(super) async fn accept(
        &self,
        db: &mut SqliteConnection,
        receipt: K::Receipt,
    ) -> Result<(), Error> {
        let (decision, thread, run) = match self.keyed.record(receipt) {
            Receipt::Launched(Launched { thread, run }) => ("launched", thread, run),
            Receipt::Sent { thread, run } => ("sent", thread, Some(run)),
        };
        let namespace = self.key.namespace.as_str();
        let key = self.key.id.as_str();
        let thread_key = thread.stored();
        let digest = self.digest.as_slice();
        let run_key = run.map(StoredId::stored);
        sqlx::query!(
            "INSERT INTO deliveries (namespace, key, thread, decision, digest, run)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            namespace,
            key,
            thread_key,
            decision,
            digest,
            run_key,
        )
        .execute(db)
        .await?;
        Ok(())
    }
}

/// How a cancellation of a keyed delivery was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cancellation {
    /// Nothing was accepted under the key, and nothing ever will be.
    Fenced,
    /// A delivery was accepted first and produced this.
    Accepted(Receipt),
}

/// Decides the delivery keyed `key` to `thread` as cancelled unless one was
/// already accepted.
pub(super) async fn cancel(
    db: &mut SqliteConnection,
    key: &RequestKey,
    thread: ThreadId,
) -> Result<Cancellation, Error> {
    match Decided::read(db, key).await? {
        Some(Decided::Accepted { receipt, .. }) => return Ok(Cancellation::Accepted(receipt)),
        Some(Decided::Cancelled) => return Ok(Cancellation::Fenced),
        None => {}
    }
    let namespace = key.namespace.as_str();
    let key_text = key.id.as_str();
    let thread_key = thread.stored();
    sqlx::query!(
        "INSERT INTO deliveries (namespace, key, thread, decision)
         VALUES (?1, ?2, ?3, 'cancelled')",
        namespace,
        key_text,
        thread_key,
    )
    .execute(db)
    .await?;
    Ok(Cancellation::Fenced)
}

/// A key's recorded decision.
enum Decided {
    Accepted { digest: Vec<u8>, receipt: Receipt },
    Cancelled,
}

impl Decided {
    async fn read(db: &mut SqliteConnection, key: &RequestKey) -> Result<Option<Self>, Error> {
        let namespace = key.namespace.as_str();
        let key_text = key.id.as_str();
        let row = sqlx::query!(
            r#"SELECT thread, decision, digest, run FROM deliveries
               WHERE namespace = ?1 AND key = ?2"#,
            namespace,
            key_text,
        )
        .fetch_optional(db)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let thread = ThreadId::from_stored(&row.thread)?;
        let run = row.run.as_deref().map(RunId::from_stored).transpose()?;
        let receipt = match (row.decision.as_str(), run) {
            ("cancelled", _) => return Ok(Some(Self::Cancelled)),
            ("launched", run) => Receipt::Launched(Launched { thread, run }),
            ("sent", Some(run)) => Receipt::Sent { thread, run },
            (decision, _) => return Err(Error::corrupt(format!("delivery decided {decision}"))),
        };
        let digest = row
            .digest
            .ok_or_else(|| Error::corrupt("an accepted delivery has no digest"))?;
        Ok(Some(Self::Accepted { digest, receipt }))
    }
}
