//! Identity for asynchronous client work.

/// Tickets order by issue: a later ticket compares greater.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(u64);

impl Ticket {
    /// Numeric identity for view keys.
    #[must_use]
    pub const fn number(self) -> u64 {
        self.0
    }

    /// Advances this ticket source and returns the new identity.
    ///
    /// # Panics
    ///
    /// Panics if every possible identity has already been issued.
    #[must_use]
    pub const fn next(&mut self) -> Self {
        self.0 = self.0.checked_add(1).expect("client ticket exhausted");
        *self
    }
}
