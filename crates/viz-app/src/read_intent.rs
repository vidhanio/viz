//! Focus-scoped automatic read-clearing state for the active thread visit.

/// Automatic read-clearing state for the currently focused thread visit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadIntent {
    /// No automatic read has been attempted for this visit.
    #[default]
    Fresh,
    /// Automatic read was emitted for this visit and must not retry.
    AutoReadAttempted,
    /// The user explicitly marked this thread unread during this visit.
    ManuallyUnread,
}

impl ReadIntent {
    /// Marks the active visit explicitly unread by the user.
    pub const fn mark_manual_unread(&mut self) {
        *self = Self::ManuallyUnread;
    }

    /// Re-arms automatic read clearing after an observed read transition,
    /// disconnect, or reconnect while preserving explicit manual unread.
    pub const fn rearm(&mut self) {
        if matches!(self, Self::AutoReadAttempted) {
            *self = Self::Fresh;
        }
    }

    /// Resets focus-scoped state after a confirmed read or focus change.
    pub const fn mark_read(&mut self) {
        *self = Self::Fresh;
    }

    /// Attempts one automatic read for the active visit, returning whether
    /// the caller should emit the metadata update.
    pub const fn begin_auto_read(&mut self) -> bool {
        match self {
            Self::Fresh => {
                *self = Self::AutoReadAttempted;
                true
            }
            Self::AutoReadAttempted | Self::ManuallyUnread => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReadIntent;

    #[test]
    fn begin_auto_read_attempts_once_until_rearmed() {
        let mut intent = ReadIntent::Fresh;
        assert!(intent.begin_auto_read());
        assert_eq!(intent, ReadIntent::AutoReadAttempted);
        assert!(!intent.begin_auto_read());
        assert!(!intent.begin_auto_read());
        intent.rearm();
        assert_eq!(intent, ReadIntent::Fresh);
        assert!(intent.begin_auto_read());
        assert_eq!(intent, ReadIntent::AutoReadAttempted);
        intent.rearm();
        assert_eq!(intent, ReadIntent::Fresh);
    }

    #[test]
    fn manual_unread_suppresses_auto_read_and_rearm_preserves_it() {
        let mut intent = ReadIntent::Fresh;
        intent.mark_manual_unread();
        assert!(!intent.begin_auto_read());
        intent.rearm();
        assert_eq!(intent, ReadIntent::ManuallyUnread);
        intent.mark_read();
        assert_eq!(intent, ReadIntent::Fresh);
        assert!(intent.begin_auto_read());
        intent.mark_read();
        assert_eq!(intent, ReadIntent::Fresh);
    }

    #[test]
    fn mark_read_resets_even_manual_unread() {
        let mut intent = ReadIntent::ManuallyUnread;
        intent.mark_read();
        assert_eq!(intent, ReadIntent::Fresh);
        let mut intent = ReadIntent::AutoReadAttempted;
        intent.mark_read();
        assert_eq!(intent, ReadIntent::Fresh);
    }
}
