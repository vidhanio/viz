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
use viz_protocol::{IdempotencyKey, Launched, RunId, ThreadId};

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

/// What a keyed request does.
#[derive(Debug, Clone, Copy)]
pub(super) enum Operation {
    Launch,
    Send,
}

impl Operation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Send => "send",
        }
    }
}

/// A launch or send its caller keyed for retry: the key and a digest of
/// everything else the request asked for.
#[derive(Debug, Clone)]
pub(super) struct Delivery {
    key: RequestKey,
    digest: [u8; 32],
}

impl Delivery {
    /// Keys `request`. The digest covers what it asks for; a request ID it
    /// carries is the key's own, the same on every retry.
    pub(super) fn new(
        key: RequestKey,
        operation: Operation,
        request: &impl serde::Serialize,
    ) -> Result<Self, Error> {
        let mut hasher = Sha256::new();
        hasher.update(operation.as_str());
        hasher.update([0]);
        hasher.update(viz_protocol::encode(request).map_err(Error::Encode)?);
        Ok(Self {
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
    ) -> Result<Option<Launched>, Error> {
        let Some(decided) = Decided::read(db, &self.key).await? else {
            return Ok(None);
        };
        match decided {
            Decided::Accepted { digest, .. } if digest != self.digest => Err(Error::invalid(
                "this request_id was already used for a different request",
            )),
            Decided::Accepted { launched, .. } => Ok(Some(launched)),
            Decided::Cancelled => Err(Error::invalid("this delivery was cancelled")),
        }
    }

    /// Records that this delivery was accepted and produced `launched`. Call
    /// in the accepting transaction, after [`Delivery::accepted`] found
    /// nothing.
    pub(super) async fn accept(
        &self,
        db: &mut SqliteConnection,
        launched: Launched,
    ) -> Result<(), Error> {
        let namespace = self.key.namespace.as_str();
        let key = self.key.id.as_str();
        let thread_key = launched.thread.stored();
        let digest = self.digest.as_slice();
        let run_key = launched.run.map(StoredId::stored);
        sqlx::query!(
            "INSERT INTO deliveries (namespace, key, thread, state, digest, run)
             VALUES (?1, ?2, ?3, 'accepted', ?4, ?5)",
            namespace,
            key,
            thread_key,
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
    Accepted(Launched),
}

/// Decides the delivery keyed `key` to `thread` as cancelled unless one was
/// already accepted.
pub(super) async fn cancel(
    db: &mut SqliteConnection,
    key: &RequestKey,
    thread: ThreadId,
) -> Result<Cancellation, Error> {
    match Decided::read(db, key).await? {
        Some(Decided::Accepted { launched, .. }) => return Ok(Cancellation::Accepted(launched)),
        Some(Decided::Cancelled) => return Ok(Cancellation::Fenced),
        None => {}
    }
    let namespace = key.namespace.as_str();
    let key_text = key.id.as_str();
    let thread_key = thread.stored();
    sqlx::query!(
        "INSERT INTO deliveries (namespace, key, thread, state)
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
    Accepted { digest: Vec<u8>, launched: Launched },
    Cancelled,
}

impl Decided {
    async fn read(db: &mut SqliteConnection, key: &RequestKey) -> Result<Option<Self>, Error> {
        let namespace = key.namespace.as_str();
        let key_text = key.id.as_str();
        let row = sqlx::query!(
            r#"SELECT thread, state, digest, run FROM deliveries
               WHERE namespace = ?1 AND key = ?2"#,
            namespace,
            key_text,
        )
        .fetch_optional(db)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        match (row.state.as_str(), row.digest) {
            ("accepted", Some(digest)) => Ok(Some(Self::Accepted {
                digest,
                launched: Launched {
                    thread: ThreadId::from_stored(&row.thread)?,
                    run: row.run.as_deref().map(RunId::from_stored).transpose()?,
                },
            })),
            ("cancelled", None) => Ok(Some(Self::Cancelled)),
            (state, _) => Err(Error::corrupt(format!("delivery in state {state}"))),
        }
    }
}
