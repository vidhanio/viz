//! What a write changed, marked at the write site.
//!
//! Every write to a table a projection or a work owner reads marks the exact
//! keys it changed in [`Dirty`] on its [`Tx`](super::db::Tx). Before commit
//! the transaction projects those keys into records; after commit it
//! publishes them with the work they name. A write no projection reads and no
//! owner acts on marks nothing.

use std::collections::BTreeSet;

use viz_protocol::{DraftId, EntryId, RunId, ThreadId};

/// A projection one transaction changed. Records are published in this
/// order (after any dirty entries, which publish in SQLite `seq` order).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    Project(String),
    /// A thread's directory summary.
    Summary(ThreadId),
    /// A thread's full state.
    State(ThreadId),
    Draft(DraftId),
    Child(ThreadId),
}

/// Durable work a commit may have made ready, named for the owner that does
/// it. A hint only: the owner rereads the rows and acts on what they say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Work {
    /// A thread's runs, questions or preparation changed. Its task rechecks
    /// what to claim, stop, steer, answer or open.
    Thread(ThreadId),
    /// A delegated task changed. Its driver rechecks it.
    Delegation(RunId),
    /// A reminder was set or settled. The timer task rechecks when the
    /// next comes due.
    Reminders,
    /// A dream started or moved on, or a bot's home appeared or went. The
    /// timer task rechecks bots' dreams.
    Dreams,
    /// A bot's Discord outbox changed. Each bot's connection rechecks what it
    /// has to send.
    Outbox,
}

/// Whether a transaction changed which paths are checkouts: a project was
/// added or removed, or a thread gained, lost, or moved its worktree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CheckoutPaths {
    #[default]
    Unchanged,
    Changed,
}

/// The projections and work owners one transaction's writes touched.
#[derive(Debug, Default)]
pub(super) struct Dirty {
    /// Entry rows touched in this transaction; projected in SQLite `seq` order
    /// before other keys so watch streams match pagination order.
    pub(super) entries: BTreeSet<EntryId>,
    pub(super) keys: BTreeSet<Key>,
    pub(super) work: BTreeSet<Work>,
    pub(super) checkout_paths: CheckoutPaths,
}

impl Dirty {
    /// Wakes `work`'s owner without changing any projection.
    pub(super) fn work(&mut self, work: Work) {
        self.work.insert(work);
    }

    /// An entry's content or reactions.
    pub(super) fn entry(&mut self, entry: EntryId) {
        self.entries.insert(entry);
    }

    /// A project's row.
    pub(super) fn project(&mut self, path: &str) {
        self.keys.insert(Key::Project(path.to_owned()));
    }

    /// A thread column both its summary and its state show.
    pub(super) fn thread(&mut self, thread: ThreadId) {
        self.thread_summary(thread);
        self.thread_state(thread);
    }

    /// A thread column only its directory summary shows: its title,
    /// lifecycle, timestamps, or cached model labels.
    pub(super) fn thread_summary(&mut self, thread: ThreadId) {
        self.keys.insert(Key::Summary(thread));
    }

    /// Something only a thread's full state shows: its session, segment, or
    /// presence.
    pub(super) fn thread_state(&mut self, thread: ThreadId) {
        self.keys.insert(Key::State(thread));
    }

    /// A run or request of `thread` changed what its summary and state show
    /// and what its task has to do.
    pub(super) fn run(&mut self, thread: ThreadId) {
        self.thread(thread);
        self.work(Work::Thread(thread));
    }

    /// A draft's row.
    pub(super) fn draft(&mut self, draft: DraftId) {
        self.keys.insert(Key::Draft(draft));
    }

    /// The latest delegation of `child`, as its parent's directory shows it.
    pub(super) fn child(&mut self, child: ThreadId) {
        self.keys.insert(Key::Child(child));
    }

    /// The set of checkout paths changed.
    pub(super) const fn checkout_paths(&mut self) {
        self.checkout_paths = CheckoutPaths::Changed;
    }
}
