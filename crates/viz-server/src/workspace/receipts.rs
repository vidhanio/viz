//! A keyed effect records its result in the transaction that accepts it.

use std::marker::PhantomData;

use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use sqlx::SqliteConnection;
use viz_protocol::{IdempotencyKey, Launched, Sent, StopScope, Stopped, ThreadId};

use super::{StoredId, db::Tx};
use crate::{error::Error, rpc::CallCtx};

pub(super) struct Operation<R> {
    name: &'static str,
    response: PhantomData<fn() -> R>,
}

pub(super) const LAUNCH: Operation<Launched> = Operation::new("launch");
pub(super) const SEND: Operation<Sent> = Operation::new("send");
pub(super) const STOP: Operation<Stopped> = Operation::new("stop");

/// The database itself scopes operator keys to this workspace. A peer acting
/// for its threads has its own namespace, even if it also proxies operators.
pub(super) fn namespace(ctx: &CallCtx) -> String {
    ctx.delegator()
        .map_or_else(|| "local".to_owned(), |peer| format!("peer:{peer}"))
}

fn digest(input: &impl Serialize) -> Result<[u8; 32], Error> {
    Ok(Sha256::digest(serde_json::to_vec(input)?).into())
}

/// What a stop's key is bound to.
pub(super) fn stop_input(thread: ThreadId, scope: StopScope) -> impl Serialize {
    (thread, scope)
}

struct Stored<R> {
    thread: ThreadId,
    digest: Vec<u8>,
    response: R,
}

impl<R: Serialize + DeserializeOwned> Operation<R> {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            response: PhantomData,
        }
    }

    pub(super) fn bind(
        self,
        ctx: &CallCtx,
        key: IdempotencyKey,
        input: &impl Serialize,
    ) -> Result<Submission<R>, Error> {
        Ok(Submission {
            operation: self,
            namespace: namespace(ctx),
            key,
            digest: digest(input)?,
        })
    }

    async fn find(
        &self,
        db: &mut SqliteConnection,
        namespace: &str,
        key: &IdempotencyKey,
    ) -> Result<Option<Stored<R>>, Error> {
        let __sqlx_arg62_0 = namespace;
        let __sqlx_arg62_1 = self.name;
        let __sqlx_arg62_2 = key.as_str();
        let row = sqlx::query!(
            "SELECT thread, digest, response FROM receipts
             WHERE namespace = ?1 AND operation = ?2 AND key = ?3",
            __sqlx_arg62_0,
            __sqlx_arg62_1,
            __sqlx_arg62_2,
        )
        .fetch_optional(db)
        .await?;
        row.map(|row| {
            Ok(Stored {
                thread: ThreadId::from_stored(&row.thread)?,
                digest: row.digest,
                response: super::from_json(&row.response)?,
            })
        })
        .transpose()
    }

    /// Delivery cancellation knows the child and key but has no prompt.
    pub(super) async fn delivered(
        &self,
        db: &mut SqliteConnection,
        namespace: &str,
        key: &IdempotencyKey,
        child: ThreadId,
    ) -> Result<Option<R>, Error> {
        Ok(self
            .find(db, namespace, key)
            .await?
            .filter(|row| row.thread == child)
            .map(|row| row.response))
    }
}

pub(super) struct Submission<R> {
    operation: Operation<R>,
    namespace: String,
    key: IdempotencyKey,
    digest: [u8; 32],
}

impl<R: Serialize + DeserializeOwned> Submission<R> {
    fn key(&self) -> &str {
        self.key.as_str()
    }

    pub(super) async fn replay(&self, db: &mut SqliteConnection) -> Result<Option<R>, Error> {
        let Some(row) = self.operation.find(db, &self.namespace, &self.key).await? else {
            return Ok(None);
        };
        if row.digest != self.digest {
            return Err(Error::invalid(format!(
                "request id `{}` was already used for a different request",
                self.key()
            )));
        }
        Ok(Some(row.response))
    }

    /// A fence prevents a new delivery, while an accepted request keeps its
    /// original response. Check inside the same transaction as acceptance.
    pub(super) async fn replay_delivery(
        &self,
        db: &mut SqliteConnection,
        child: Option<ThreadId>,
    ) -> Result<Option<R>, Error> {
        let replay = self.replay(db).await?;
        if replay.is_none()
            && let Some(child) = child
            && {
                let namespace = self.namespace.clone();
                let child = child.stored();
                let key = self.key();
                sqlx::query_scalar!(
                    "SELECT EXISTS (SELECT 1 FROM cancelled_deliveries
                     WHERE namespace = ?1 AND child = ?2 AND request_id = ?3) != 0",
                    namespace,
                    child,
                    key,
                )
                .fetch_one(db)
                .await?
                    != 0
            }
        {
            return Err(Error::invalid("delegated delivery was cancelled"));
        }
        Ok(replay)
    }

    #[expect(
        clippy::future_not_send,
        reason = "receipts are written only inside the single-writer transaction future"
    )]
    pub(super) async fn record(
        &self,
        tx: &mut Tx<'_>,
        thread: ThreadId,
        response: &R,
    ) -> Result<(), Error> {
        let __sqlx_arg64_0 = self.namespace.clone();
        let __sqlx_arg64_1 = self.operation.name;
        let __sqlx_arg64_2 = self.key();
        let __sqlx_arg64_3 = self.digest.as_slice();
        let __sqlx_arg64_4 = thread.stored();
        let __sqlx_arg64_5 = super::json(response)?;
        sqlx::query!(
            "INSERT INTO receipts (namespace, operation, key, digest, thread, response)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            __sqlx_arg64_0,
            __sqlx_arg64_1,
            __sqlx_arg64_2,
            __sqlx_arg64_3,
            __sqlx_arg64_4,
            __sqlx_arg64_5,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}
