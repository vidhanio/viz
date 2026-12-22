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
    /// Resets state for a genuine focus change to a new visit.
    pub const fn on_focus_change(&mut self) {
        *self = Self::Fresh;
    }

    /// Marks the active visit explicitly unread by the user.
    pub const fn mark_manual_unread(&mut self) {
        *self = Self::ManuallyUnread;
    }

    /// Clears explicit manual-unread state when the user marks the thread read.
    pub const fn clear_manual_unread(&mut self) {
        if matches!(self, Self::ManuallyUnread) {
            *self = Self::Fresh;
        }
    }

    /// Re-arms automatic read clearing after an observed read transition,
    /// disconnect, or reconnect while preserving explicit manual unread.
    pub const fn rearm(&mut self) {
        if matches!(self, Self::AutoReadAttempted) {
            *self = Self::Fresh;
        }
    }

    /// Clears both attempt and manual-unread state after a confirmed read.
    pub const fn mark_read(&mut self) {
        if matches!(self, Self::ManuallyUnread | Self::AutoReadAttempted) {
            *self = Self::Fresh;
        }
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
        intent.clear_manual_unread();
        assert_eq!(intent, ReadIntent::Fresh);
        assert!(intent.begin_auto_read());
        intent.mark_read();
        assert_eq!(intent, ReadIntent::Fresh);
    }

    #[test]
    fn focus_change_resets_even_manual_unread() {
        let mut intent = ReadIntent::ManuallyUnread;
        intent.on_focus_change();
        assert_eq!(intent, ReadIntent::Fresh);
    }
}
