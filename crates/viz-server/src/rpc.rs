//! Typed RPC dispatch with capability-scoped authorization.
//!
//! Only the transport adapter decodes input and encodes results; every route
//! enforces [`viz_protocol::Method::SCOPE`] against the caller's authenticated
//! [`CallCtx`] before parsing params or invoking a typed operation.

mod handlers;

use std::{future::Future, pin::Pin, sync::Arc};

use serde::de::DeserializeOwned;
use sqlx::SqliteConnection;
use viz_protocol::{Method, RunId, SegmentId, ThreadId, flat_operations, limits};

use crate::{
    error::{Error, RequestError},
    server::{Server, socket},
    wire::encode_response,
};

/// Authenticated transport principal established by the connection handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Principal {
    /// Local user connected over the `0600` Unix domain socket.
    Local,
    /// Peer environment asserted by a caller on the private Unix socket.
    Peer(Arc<str>),
    /// A thread's agent, through its MCP tools, by a binding this server
    /// minted.
    Thread(ThreadId),
    /// A bot's agent, in its home thread `home`. It is a thread too.
    Bot {
        home: ThreadId,
        bot: viz_protocol::BotHandle,
    },
}

/// How long an agent's tool authority lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tenure {
    /// While the tool's segment is its thread's open one.
    Segment,
    /// Only while a turn also runs in that open segment.
    Turn,
}

/// The segment, tenure, and running turn an agent tool carries into its
/// transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AgentAuthority {
    pub(crate) thread: ThreadId,
    pub(crate) segment: SegmentId,
    pub(crate) tenure: Tenure,
    /// The turn this call was admitted for; required for `Tenure::Turn`.
    pub(crate) run: Option<RunId>,
}

impl AgentAuthority {
    /// Verifies inside the committing transaction that the segment is still
    /// its thread's open one and, for turn-scoped tools, that a run still
    /// executes there.
    pub(crate) async fn authorize(&self, db: &mut SqliteConnection) -> Result<(), Error> {
        let thread_bytes = self.thread.as_uuid();
        let segment_bytes = self.segment.as_uuid();
        let thread = thread_bytes.as_bytes().as_slice();
        let segment = segment_bytes.as_bytes().as_slice();
        let open: i64 = sqlx::query_scalar!(
            "SELECT EXISTS (SELECT 1 FROM segments
                            WHERE id = ?1 AND thread = ?2 AND closed_at IS NULL) != 0",
            segment,
            thread,
        )
        .fetch_one(&mut *db)
        .await?;
        if open == 0 {
            return Err(Error::invalid(format!(
                "revoked segment binding: {} is no longer its thread's open segment",
                self.segment
            )));
        }
        if self.tenure == Tenure::Turn {
            let Some(run) = self.run else {
                return Err(Error::invalid(
                    "this tool acts for a turn, and none is running in this session",
                ));
            };
            let run_bytes = run.as_uuid();
            let run = run_bytes.as_bytes().as_slice();
            let running: i64 = sqlx::query_scalar!(
                "SELECT EXISTS (SELECT 1 FROM runs
                                WHERE id = ?1 AND thread = ?2 AND segment = ?3
                                  AND status = 'running') != 0",
                run,
                thread,
                segment,
            )
            .fetch_one(&mut *db)
            .await?;
            if running == 0 {
                return Err(Error::invalid(
                    "this tool acts for a turn that is no longer running in this segment",
                ));
            }
        }
        Ok(())
    }
}

/// Authenticated caller context threaded through every RPC dispatch and
/// content-plane session.
#[derive(Debug, Clone)]
pub(crate) struct CallCtx {
    pub(crate) principal: Principal,
    pub(crate) scope: viz_protocol::MethodScope,
    pub(crate) authority: Option<AgentAuthority>,
}

impl CallCtx {
    /// Context for an operator session: a client of this environment,
    /// including a user whose client is proxied here through a peer.
    pub(crate) const fn operator(principal: Principal) -> Self {
        Self {
            principal,
            scope: viz_protocol::MethodScope::OPERATOR,
            authority: None,
        }
    }

    /// Context for the agent of `thread`, whose home it is when `bot`
    /// names a bot: its tools act as that thread, and a bot's include its
    /// own, under `authority`.
    pub(crate) fn agent(
        thread: ThreadId,
        bot: Option<viz_protocol::BotHandle>,
        authority: AgentAuthority,
    ) -> Self {
        use viz_protocol::MethodScope;
        bot.map_or(
            Self {
                principal: Principal::Thread(thread),
                scope: MethodScope::THREAD,
                authority: Some(authority),
            },
            |bot| Self {
                principal: Principal::Bot { home: thread, bot },
                scope: MethodScope::THREAD.union(MethodScope::BOT),
                authority: Some(authority),
            },
        )
    }

    /// This caller with an agent authority attached, for work a delegated
    /// tool starts locally under the same fence.
    pub(crate) const fn carrying(mut self, authority: AgentAuthority) -> Self {
        self.authority = Some(authority);
        self
    }

    /// The agent authority this call carries, if it is an agent tool call.
    pub(crate) const fn agent_authority(&self) -> Option<AgentAuthority> {
        self.authority
    }

    /// The agent authority a bot-only call must carry.
    pub(crate) fn require_agent_authority(&self) -> Result<AgentAuthority, Error> {
        self.authority
            .ok_or_else(|| Error::invalid("only a thread's agent can call this"))
    }

    /// Verifies this call's agent authority inside a write transaction;
    /// operator and peer calls carry none and are governed by their scope.
    pub(crate) async fn authorize_agent_write(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<(), Error> {
        match self.authority {
            Some(authority) => authority.authorize(db).await,
            None => Ok(()),
        }
    }

    /// The thread a call acts as: the caller, when a thread's agent calls.
    pub(crate) const fn caller_thread(&self) -> Option<ThreadId> {
        match self.principal {
            Principal::Thread(thread) | Principal::Bot { home: thread, .. } => Some(thread),
            Principal::Local | Principal::Peer(_) => None,
        }
    }

    /// The bot whose agent calls, in its home.
    pub(crate) const fn bot(&self) -> Option<&viz_protocol::BotHandle> {
        match &self.principal {
            Principal::Bot { bot, .. } => Some(bot),
            Principal::Local | Principal::Peer(_) | Principal::Thread(_) => None,
        }
    }

    /// The bot a bot-only call acts as.
    pub(crate) fn require_bot(&self) -> Result<&viz_protocol::BotHandle, Error> {
        self.bot()
            .ok_or_else(|| Error::invalid("only a bot's agent can call this"))
    }

    /// The thread a thread-only call acts as.
    pub(crate) fn require_thread(&self) -> Result<ThreadId, Error> {
        self.caller_thread()
            .ok_or_else(|| Error::invalid("only a thread's agent can call this"))
    }

    /// Context for a peer acting as itself: delegating, or reading threads
    /// for its agents.
    pub(crate) const fn peer(principal: Principal) -> Self {
        Self {
            principal,
            scope: viz_protocol::MethodScope::PEER,
            authority: None,
        }
    }

    pub(crate) fn authorize<M: Method>(&self) -> Result<(), Error> {
        self.require(M::SCOPE, M::NAME)
    }

    pub(crate) fn params<M: Method>(&self, raw: &[u8]) -> Result<M, Error> {
        self.authorize::<M>()?;
        parse(raw)
    }

    /// The environment this connection delegates for: `Some` only on a peer
    /// link (`x-viz-peer-rpc`), which acts for one of its threads.
    ///
    /// A user proxied through a peer also arrives as [`Principal::Peer`], but
    /// with operator scope: they act as themselves, so their launches are
    /// local children and their answers are the user's. The scope, not the
    /// principal, is the authority.
    pub(crate) fn delegator(&self) -> Option<&str> {
        match &self.principal {
            Principal::Peer(source)
                if !self.scope.intersects(viz_protocol::MethodScope::OPERATOR) =>
            {
                Some(source)
            }
            Principal::Peer(_)
            | Principal::Local
            | Principal::Thread(_)
            | Principal::Bot { .. } => None,
        }
    }

    /// Caller namespace for idempotency keys stored on `threads` and `runs`.
    pub(crate) fn request_namespace(&self) -> String {
        self.delegator()
            .map_or_else(|| "local".to_owned(), |peer| format!("peer:{peer}"))
    }

    /// Verifies that this caller holds at least one capability bit in
    /// `required`.
    pub(crate) fn require(
        &self,
        required: viz_protocol::MethodScope,
        label: &str,
    ) -> Result<(), Error> {
        if self.scope.intersects(required) {
            Ok(())
        } else {
            Err(RequestError::Forbidden(label.to_owned()).into())
        }
    }
}

pub(crate) fn parse<T: DeserializeOwned>(raw: &[u8]) -> Result<T, Error> {
    viz_protocol::decode(raw).map_err(Error::Params)
}

pub(crate) fn unknown(method: &str) -> Error {
    RequestError::UnknownMethod(method.to_owned()).into()
}

type RpcResult<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, Error>> + Send + 'a>>;
pub(crate) type ServiceCall<C> = for<'a> fn(&'a C, &'a CallCtx, &'a [u8]) -> RpcResult<'a>;
type SessionCall<C> = for<'a> fn(&'a mut C, &'a CallCtx, &'a [u8]) -> RpcResult<'a>;

#[derive(Clone, Copy)]
pub(crate) enum Route {
    Service(ServiceCall<Server>),
    Subscription(SessionCall<socket::Subscriptions>),
    Checkout(SessionCall<socket::CheckoutWatches>),
}

/// The server's handler for one service-lane operation.
pub(crate) trait Handle<M: Method> {
    async fn handle(&self, ctx: &CallCtx, input: M) -> Result<M::WireResponse, Error>;
}

/// A connection-owned handler for one session- or checkout-lane operation.
pub(crate) trait HandleOnConnection<M: Method> {
    async fn handle(&mut self, ctx: &CallCtx, input: M) -> Result<M::WireResponse, Error>;
}

/// Generates the one method-name dispatch table from the operations
/// registry. Each route enforces its method's declared scope, parses its
/// typed params and encodes its typed response; a registered operation
/// without a handler fails to compile.
macro_rules! routes {
    (@service $params:ty) => {
        Route::Service(|server, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<$params>(raw)?;
                encode_response::<$params>(&Handle::<$params>::handle(server, ctx, input).await?)
            })
        })
    };
    (@session $params:ty) => {
        Route::Subscription(|state, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<$params>(raw)?;
                encode_response::<$params>(
                    &HandleOnConnection::<$params>::handle(state, ctx, input).await?,
                )
            })
        })
    };
    (@checkout $params:ty) => {
        Route::Checkout(|state, ctx, raw| {
            Box::pin(async move {
                let input = ctx.params::<$params>(raw)?;
                encode_response::<$params>(
                    &HandleOnConnection::<$params>::handle(state, ctx, input).await?,
                )
            })
        })
    };
    ($($lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident;)*) => {
        pub(crate) fn route(method: &str) -> Option<Route> {
            match method {
                $(<$params as Method>::NAME => Some(routes!(@$lane $params)),)*
                _ => None,
            }
        }
    };
}

viz_protocol::operations!(flat_operations, routes);

pub(crate) fn bounded(hard: usize, requested: u64) -> usize {
    usize::try_from(requested).unwrap_or(usize::MAX).min(hard)
}

pub(crate) fn whole(what: &str, total: u64, limit: usize) -> Result<(), Error> {
    if total > limit as u64 {
        return Err(Error::invalid(format!(
            "{what} too large to transfer ({} MiB > {} MiB)",
            total.div_ceil(limits::MIB as u64),
            (limit as u64).div_ceil(limits::MIB as u64)
        )));
    }
    Ok(())
}

fn page_limit(limit: Option<u16>, default: usize) -> Result<usize, Error> {
    match limit {
        None => Ok(default),
        Some(limit @ 1..=limits::MAX_PAGE_LIMIT) => Ok(limit.into()),
        Some(_) => Err(Error::invalid(format!(
            "limit must be between 1 and {}",
            limits::MAX_PAGE_LIMIT
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_peer_link_delegates() {
        let peer = || Principal::Peer(Arc::from("laptop"));
        assert_eq!(CallCtx::peer(peer()).delegator(), Some("laptop"));
        assert_eq!(CallCtx::operator(peer()).delegator(), None);
        assert_eq!(CallCtx::operator(Principal::Local).delegator(), None);
    }
}
