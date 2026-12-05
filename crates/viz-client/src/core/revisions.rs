//! Committed entry revisions for the transcript windows of one open thread.
//!
//! A history page and the live thread watch travel over different streams, so
//! a page can be built from an older row than a revision already delivered by
//! the watch. Windows that are rebuilt from a page would otherwise install the
//! stale row. The desktop references the entries installed in its transcript
//! and detached history window, plus every entry that arrives while a page
//! request is outstanding: the requested page may contain an entry whose
//! revision the watch delivered before the page was read, and callers cannot
//! know which entries those are until the page arrives.
//!
//! Installed windows own their references independently, so replacing or
//! closing one window does not release an entry that the other still shows.
//! A pending request owns only the revisions it observed; installing its page
//! transfers the revisions the page used into the installed-window index.

use std::collections::{HashMap, HashSet};

use viz_protocol::{Entry, EntryAnchor, EntryId};

use super::Ticket;

/// One transcript window that can retain entry revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RevisionWindow {
    /// The watched transcript installed for the open thread.
    Transcript,
    /// The detached search-centered history window.
    History,
}

/// Newest observed revision for entries installed in this thread's windows.
#[derive(Debug, Clone, Default)]
pub struct EntryRevisions {
    windows: HashMap<RevisionWindow, HashSet<EntryId>>,
    latest: HashMap<EntryId, Entry>,
}

impl EntryRevisions {
    /// Replaces the entries retained for one window.
    pub fn set_window(
        &mut self,
        window: RevisionWindow,
        entries: impl IntoIterator<Item = EntryId>,
    ) {
        let entries: HashSet<EntryId> = entries.into_iter().collect();
        if entries.is_empty() {
            self.windows.remove(&window);
        } else {
            self.windows.insert(window, entries);
        }
        self.prune();
    }

    /// Adds entries newly installed in one window without disturbing the
    /// references held by the other.
    pub fn add_window_entries(
        &mut self,
        window: RevisionWindow,
        entries: impl IntoIterator<Item = EntryId>,
    ) {
        let mut entries = entries.into_iter();
        let Some(first) = entries.next() else {
            return;
        };
        let retained = self.windows.entry(window).or_default();
        let mut added = retained.insert(first);
        for entry in entries {
            added |= retained.insert(entry);
        }
        if added {
            self.prune();
        }
    }

    /// Releases one window's references.
    pub fn clear_window(&mut self, window: RevisionWindow) {
        if self.windows.remove(&window).is_some() {
            self.prune();
        }
    }

    /// Retains a higher revision for an entry an installed window references.
    pub fn observe<'a>(&mut self, entries: impl IntoIterator<Item = &'a Entry>) {
        for entry in entries {
            if self.is_referenced(entry.id) {
                retain_newer(&mut self.latest, entry);
            }
        }
    }

    /// Replaces page entries with newer retained revisions.
    ///
    /// Returns whether any row was replaced.
    pub fn reconcile(&self, entries: &mut [Entry]) -> bool {
        let mut replaced = false;
        for entry in entries.iter_mut() {
            if let Some(newer) = self.latest.get(&entry.id)
                && newer.rev > entry.rev
            {
                *entry = newer.clone();
                replaced = true;
            }
        }
        replaced
    }

    /// Drops every window reference and retained revision.
    pub fn forget(&mut self) {
        self.windows.clear();
        self.latest.clear();
    }

    fn is_referenced(&self, entry: EntryId) -> bool {
        self.windows.values().any(|window| window.contains(&entry))
    }

    fn prune(&mut self) {
        let windows = &self.windows;
        self.latest
            .retain(|entry, _| windows.values().any(|window| window.contains(entry)));
    }
}

/// One outstanding history page request and the revisions observed while it
/// was in flight.
#[derive(Debug, Clone)]
pub struct PendingHistory {
    anchor: EntryAnchor,
    ticket: Ticket,
    revisions: HashMap<EntryId, Entry>,
}

impl PendingHistory {
    /// Starts a request for `anchor` identified by `ticket`.
    #[must_use]
    pub fn new(anchor: EntryAnchor, ticket: Ticket) -> Self {
        Self {
            anchor,
            ticket,
            revisions: HashMap::new(),
        }
    }

    /// The page position this request is waiting for.
    #[must_use]
    pub const fn anchor(&self) -> EntryAnchor {
        self.anchor
    }

    /// Whether a completion belongs to this request.
    #[must_use]
    pub fn matches(&self, anchor: EntryAnchor, ticket: Ticket) -> bool {
        self.anchor == anchor && self.ticket == ticket
    }

    /// Retains the newest revision of every entry delivered while waiting.
    pub fn observe<'a>(&mut self, entries: impl IntoIterator<Item = &'a Entry>) {
        for entry in entries {
            retain_newer(&mut self.revisions, entry);
        }
    }

    /// Replaces page rows with revisions newer than either this request or an
    /// installed window has seen.
    ///
    /// Returns whether any row was replaced.
    pub fn reconcile(&self, installed: &EntryRevisions, entries: &mut [Entry]) -> bool {
        let mut replaced = false;
        for entry in entries.iter_mut() {
            let newest = match (
                self.revisions.get(&entry.id),
                installed.latest.get(&entry.id),
            ) {
                (Some(pending), Some(installed)) if installed.rev > pending.rev => installed,
                (Some(pending), _) => pending,
                (None, Some(installed)) => installed,
                (None, None) => continue,
            };
            if newest.rev > entry.rev {
                *entry = newest.clone();
                replaced = true;
            }
        }
        replaced
    }
}

fn retain_newer(latest: &mut HashMap<EntryId, Entry>, entry: &Entry) {
    if latest
        .get(&entry.id)
        .is_none_or(|known| entry.rev > known.rev)
    {
        latest.insert(entry.id, entry.clone());
    }
}

#[cfg(test)]
mod tests {
    use viz_protocol::{EntryData, Prompt};

    use super::*;

    const ENTRY: EntryId = EntryId::from_u128(9);
    const OTHER: EntryId = EntryId::from_u128(10);

    fn entry(id: EntryId, rev: u64, text: &str) -> Entry {
        Entry {
            id,
            rev,
            full: None,
            data: EntryData::Prompt {
                prompt: Prompt::new(text),
            },
        }
    }

    fn pending() -> PendingHistory {
        PendingHistory::new(EntryAnchor::Latest, Ticket::default())
    }

    fn text(entry: &Entry) -> &str {
        match &entry.data {
            EntryData::Prompt { prompt } => prompt.text.as_str(),
            _ => panic!("expected prompt entry"),
        }
    }

    #[test]
    fn a_request_retains_an_entry_the_page_has_not_referenced_yet() {
        let revisions = EntryRevisions::default();
        let mut pending = pending();
        pending.observe([&entry(OTHER, 1, "new")]);
        let mut page = vec![entry(OTHER, 0, "old")];

        assert!(pending.reconcile(&revisions, &mut page));
        assert_eq!(text(&page[0]), "new");
    }

    #[test]
    fn a_page_that_was_not_requested_does_not_replace_an_unreferenced_row() {
        let mut revisions = EntryRevisions::default();
        revisions.observe([&entry(OTHER, 1, "new")]);
        let mut page = vec![entry(OTHER, 0, "old")];

        assert!(!revisions.reconcile(&mut page));
        assert_eq!(text(&page[0]), "old");
    }

    #[test]
    fn a_request_uses_the_revision_an_installed_window_already_holds() {
        let mut revisions = EntryRevisions::default();
        revisions.set_window(RevisionWindow::Transcript, [ENTRY]);
        revisions.observe([&entry(ENTRY, 1, "new")]);
        let pending = pending();
        let mut page = vec![entry(ENTRY, 0, "old")];

        assert!(pending.reconcile(&revisions, &mut page));
        assert_eq!(text(&page[0]), "new");
    }

    #[test]
    fn a_window_keeps_its_revision_after_the_request_ends() {
        let mut revisions = EntryRevisions::default();
        revisions.set_window(RevisionWindow::Transcript, [ENTRY]);
        let mut pending = pending();
        revisions.observe([&entry(ENTRY, 1, "new")]);
        pending.observe([&entry(ENTRY, 1, "new")]);
        drop(pending);
        let mut page = vec![entry(ENTRY, 0, "old")];

        assert!(revisions.reconcile(&mut page));
        assert_eq!(text(&page[0]), "new");
    }

    #[test]
    fn an_equal_or_older_revision_never_replaces_the_page() {
        let mut revisions = EntryRevisions::default();
        revisions.set_window(RevisionWindow::Transcript, [ENTRY]);
        revisions.observe([&entry(ENTRY, 1, "known")]);
        let mut same = vec![entry(ENTRY, 1, "same")];
        let mut newer = vec![entry(ENTRY, 2, "newer")];

        assert!(!revisions.reconcile(&mut same));
        assert_eq!(text(&same[0]), "same");
        assert!(!revisions.reconcile(&mut newer));
        assert_eq!(text(&newer[0]), "newer");
    }

    #[test]
    fn clearing_a_window_releases_its_revisions() {
        let mut revisions = EntryRevisions::default();
        revisions.set_window(RevisionWindow::Transcript, [ENTRY]);
        revisions.observe([&entry(ENTRY, 1, "new")]);
        revisions.clear_window(RevisionWindow::Transcript);
        let mut page = vec![entry(ENTRY, 0, "old")];

        assert!(!revisions.reconcile(&mut page));
        assert_eq!(text(&page[0]), "old");
    }

    #[test]
    fn replacing_a_window_releases_an_entry_only_the_old_window_showed() {
        let mut revisions = EntryRevisions::default();
        revisions.set_window(RevisionWindow::History, [ENTRY]);
        revisions.observe([&entry(ENTRY, 1, "new")]);
        revisions.set_window(RevisionWindow::History, [OTHER]);
        let mut old = vec![entry(ENTRY, 0, "old")];
        let mut shown = vec![entry(OTHER, 0, "shown")];

        assert!(!revisions.reconcile(&mut old));
        assert!(!revisions.reconcile(&mut shown));
    }

    #[test]
    fn one_window_closing_keeps_the_other_windows_revision() {
        let mut revisions = EntryRevisions::default();
        revisions.set_window(RevisionWindow::Transcript, [ENTRY]);
        revisions.set_window(RevisionWindow::History, [ENTRY]);
        revisions.observe([&entry(ENTRY, 1, "new")]);
        revisions.clear_window(RevisionWindow::History);
        let mut page = vec![entry(ENTRY, 0, "old")];

        assert!(revisions.reconcile(&mut page));
        assert_eq!(text(&page[0]), "new");
    }

    #[test]
    fn forgetting_releases_every_window_revision() {
        let mut revisions = EntryRevisions::default();
        revisions.set_window(RevisionWindow::Transcript, [ENTRY]);
        revisions.observe([&entry(ENTRY, 1, "new")]);
        revisions.forget();
        let mut page = vec![entry(ENTRY, 0, "old")];

        assert!(!revisions.reconcile(&mut page));
        assert_eq!(text(&page[0]), "old");
    }
}
