//! A keyed effect records its result in the transaction that accepts it.

use std::marker::PhantomData;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use viz_protocol::{IdempotencyKey, Launched, Sent, StopScope, Stopped, ThreadId};

use super::{db::Tx, store};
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

fn digest(input: &impl Serialize) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(input).expect("receipt parameters serialize to JSON")).into()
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
    ) -> Submission<R> {
        Submission {
            operation: self,
            namespace: namespace(ctx),
            key,
            digest: digest(input),
        }
    }

    fn find(
        &self,
        db: &Connection,
        namespace: &str,
        key: &IdempotencyKey,
    ) -> Result<Option<Stored<R>>, Error> {
        let row = db
            .prepare_cached(
                "SELECT thread, digest, response FROM receipts
                 WHERE namespace = ?1 AND operation = ?2 AND key = ?3",
            )?
            .query_row(params![namespace, self.name, key.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?))
            })
            .optional()?;
        row.map(|(thread, digest, response)| {
            Ok(Stored {
                thread,
                digest,
                response: store::from_json(&response)?,
            })
        })
        .transpose()
    }

    /// Delivery cancellation knows the child and key but has no prompt.
    pub(super) fn delivered(
        &self,
        db: &Connection,
        namespace: &str,
        key: &IdempotencyKey,
        child: ThreadId,
    ) -> Result<Option<R>, Error> {
        Ok(self
            .find(db, namespace, key)?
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

    pub(super) fn replay(&self, db: &Connection) -> Result<Option<R>, Error> {
        let Some(row) = self.operation.find(db, &self.namespace, &self.key)? else {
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
    pub(super) fn replay_delivery(
        &self,
        db: &Connection,
        child: Option<ThreadId>,
    ) -> Result<Option<R>, Error> {
        let replay = self.replay(db)?;
        if replay.is_none()
            && let Some(child) = child
            && db.query_row(
                "SELECT EXISTS (SELECT 1 FROM cancelled_deliveries
                 WHERE namespace = ?1 AND child = ?2 AND request_id = ?3)",
                params![self.namespace, child, self.key()],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(Error::invalid("delegated delivery was cancelled"));
        }
        Ok(replay)
    }

    pub(super) fn record(&self, tx: &Tx<'_>, thread: ThreadId, response: &R) -> Result<(), Error> {
        tx.execute(
            "INSERT INTO receipts (namespace, operation, key, digest, thread, response)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                self.namespace,
                self.operation.name,
                self.key(),
                self.digest.as_slice(),
                thread,
                store::json(response)?,
            ],
        )?;
        Ok(())
    }
}
