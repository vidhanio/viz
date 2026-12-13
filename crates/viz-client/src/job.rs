use crate::{Error, SessionId, Ticket};

/// A request bound to the session and ticket that issued it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Job<R> {
    pub(crate) session: SessionId,
    pub(crate) ticket: Ticket,
    pub(crate) request: R,
}

/// A completed request awaiting admission by its owner.
#[derive(Debug)]
pub struct Reply<R, T>(pub(crate) Job<R>, pub(crate) T);

impl<R> Job<R> {
    pub(crate) const fn new(session: SessionId, ticket: Ticket, request: R) -> Self {
        Self {
            session,
            ticket,
            request,
        }
    }

    /// Complete a request that could not be dispatched.
    #[must_use]
    pub fn offline<T>(self) -> Reply<R, crate::Result<T>> {
        Reply(self, Err(Error::Closed("Offline".into())))
    }
}

impl<R, T> Reply<R, T> {
    pub(crate) fn admit(
        self,
        session: Option<SessionId>,
        expected: Option<Ticket>,
    ) -> Option<(R, T)> {
        (session == Some(self.0.session) && expected == Some(self.0.ticket))
            .then_some((self.0.request, self.1))
    }
}
