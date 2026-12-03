//! Typed JSON-RPC dispatch with capability-scoped authorization.
//!
//! Only the transport adapter decodes input and encodes results; every route
//! enforces [`viz_protocol::Method::SCOPE`] against the caller's authenticated
//! [`CallCtx`] before parsing params or invoking its typed [`Handler`].

use std::{future::Future, sync::Arc};

use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use viz_protocol::{ClientInfo, Method, MethodScope};

use crate::error::{Error, RequestError};

/// Authenticated transport principal injected by the Unix socket upgrade guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Principal {
    /// Local user connected over the `0600` Unix domain socket.
    Local,
    /// Peer environment asserted by a caller on the private Unix socket.
    Peer(Arc<str>),
}

impl Principal {
    /// Stable principal key scoping staged content-plane blob leases.
    pub(crate) fn key(&self) -> String {
        match self {
            Self::Local => "local".to_owned(),
            Self::Peer(id) => format!("peer:{id}"),
        }
    }
}

/// Authenticated caller context threaded through every RPC dispatch and
/// content-plane session.
#[derive(Debug, Clone)]
pub(crate) struct CallCtx {
    pub(crate) principal: Principal,
    pub(crate) scope: MethodScope,
    pub(crate) client: Option<ClientInfo>,
}

impl CallCtx {
    /// Context for an authenticated WebSocket session after `hello`.
    pub(crate) const fn websocket(principal: Principal, client: ClientInfo) -> Self {
        Self {
            principal,
            scope: MethodScope::OPERATOR,
            client: Some(client),
        }
    }

    /// Context for a peer acting as itself: delegating, or reading threads
    /// for its agents.
    pub(crate) const fn peer(principal: Principal) -> Self {
        Self {
            principal,
            scope: MethodScope::PEER,
            client: None,
        }
    }

    /// Context for an agent's tool call on this environment, which the tool
    /// list itself restricts.
    pub(crate) const fn tool() -> Self {
        Self {
            principal: Principal::Local,
            scope: MethodScope::OPERATOR,
            client: None,
        }
    }

    /// Initial hello has its own capability before a session exists.
    pub(crate) const fn handshake(principal: Principal) -> Self {
        Self {
            principal,
            scope: MethodScope::HANDSHAKE,
            client: None,
        }
    }

    pub(crate) fn authorize<M: Method>(&self) -> Result<(), Error> {
        self.require(M::SCOPE, M::NAME)
    }

    pub(crate) fn params<M: Method>(&self, raw: &str) -> Result<M, Error> {
        self.authorize::<M>()?;
        parse(raw)
    }

    /// Peer environment ID asserted on the private Unix socket.
    pub(crate) fn peer_id(&self) -> Option<&str> {
        match &self.principal {
            Principal::Peer(source) => Some(source),
            Principal::Local => None,
        }
    }

    /// Verifies that this caller holds at least one capability bit in
    /// `required`.
    pub(crate) fn require(&self, required: MethodScope, label: &str) -> Result<(), Error> {
        if self.scope.intersects(required) {
            Ok(())
        } else {
            Err(
                RequestError::Forbidden(format!("{label} is not permitted for this session"))
                    .into(),
            )
        }
    }
}

pub(crate) trait Handler<M: Method>: Sync {
    fn handle(
        &self,
        ctx: &CallCtx,
        input: M,
    ) -> impl Future<Output = Result<M::Response, Error>> + Send;
}

pub(crate) async fn invoke<M: Method>(
    service: &impl Handler<M>,
    ctx: &CallCtx,
    input: impl FnOnce() -> Result<M, Error> + Send,
) -> Result<M::Response, Error> {
    ctx.authorize::<M>()?;
    service.handle(ctx, input()?).await
}

/// Session mutations run serially with their subscription state.
pub(crate) trait SessionHandler<M: Method>: Send {
    fn handle(
        &mut self,
        ctx: &CallCtx,
        input: M,
    ) -> impl Future<Output = Result<M::Response, Error>> + Send;
}

pub(crate) async fn session_call<C: SessionHandler<M>, M: Method>(
    session: &mut C,
    ctx: &CallCtx,
    raw: &str,
) -> Result<Box<RawValue>, Error> {
    crate::wire::encode(session.handle(ctx, ctx.params::<M>(raw)?).await?)
}

pub(crate) fn parse<T: DeserializeOwned>(raw: &str) -> Result<T, Error> {
    serde_json::from_str(raw).map_err(|error| Error::invalid(error.to_string()))
}

pub(crate) fn unknown(method: &str) -> Error {
    RequestError::UnknownMethod(format!("unknown method {method}")).into()
}

/// Declare each procedure once, binding its canonical `viz_protocol::Method`
/// (and its declared [`MethodScope`]) directly to its typed implementation.
macro_rules! handlers {
    ($context:ty { $($body:tt)+ }) => {
        crate::rpc::handlers!($context, $($body)+);
    };
    ($context:ty,
        $method:ty, sync |$receiver:ident, $pattern:pat_param| $body:block $($rest:tt)*
    ) => {
        impl crate::rpc::Handler<$method> for $context {
            fn handle(
                &self,
                _ctx: &crate::rpc::CallCtx,
                input: $method,
            ) -> impl std::future::Future<Output = Result<
                <$method as viz_protocol::Method>::Response,
                crate::error::Error,
            >> {
                let $receiver = self;
                let $pattern = input;
                std::future::ready($body)
            }
        }
        crate::rpc::handlers!($context, $($rest)*);
    };
    ($context:ty,
        $method:ty, |$receiver:ident, $ctx:ident, $pattern:pat_param| $body:block $($rest:tt)*
    ) => {
        impl crate::rpc::Handler<$method> for $context {
            async fn handle(
                &self,
                $ctx: &crate::rpc::CallCtx,
                input: $method,
            ) -> Result<
                <$method as viz_protocol::Method>::Response,
                crate::error::Error,
            > {
                let $receiver = self;
                let $pattern = input;
                $body
            }
        }
        crate::rpc::handlers!($context, $($rest)*);
    };
    ($context:ty,
        $method:ty, |$receiver:ident, $pattern:pat_param| $body:block $($rest:tt)*
    ) => {
        impl crate::rpc::Handler<$method> for $context {
            async fn handle(
                &self,
                _ctx: &crate::rpc::CallCtx,
                input: $method,
            ) -> Result<
                <$method as viz_protocol::Method>::Response,
                crate::error::Error,
            > {
                let $receiver = self;
                let $pattern = input;
                $body
            }
        }
        crate::rpc::handlers!($context, $($rest)*);
    };
    ($context:ty,) => {};
}
pub(crate) use handlers;
