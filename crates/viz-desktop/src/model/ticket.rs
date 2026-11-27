//! Identity for asynchronous desktop work.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Ticket(u64);

impl Ticket {
    /// Numeric identity for view keys.
    pub const fn number(self) -> u64 {
        self.0
    }

    pub(super) const fn next(&mut self) -> Self {
        self.0 = self.0.checked_add(1).expect("desktop ticket exhausted");
        *self
    }
}
