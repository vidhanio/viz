//! Open tab strip keyed by [`ThreadKey`] with MRU close fallback.

use std::collections::BTreeSet;

use viz_client::{FleetState, ThreadKey, short_thread_id};
use viz_protocol::{HarnessPresence, ThreadStatus};

use crate::drafts::{DraftTarget, Drafts};

/// One open tab's rendered metadata.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool mirrors an independent tab indicator"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabView {
    /// Tab identity.
    pub key: ThreadKey,
    /// Display title, falling back to the short thread id.
    pub title: String,
    /// `@env` badge when the fleet has more than one environment.
    pub env_badge: Option<String>,
    /// Live thread status.
    pub status: ThreadStatus,
    /// Whether the tab needs attention (pending question or error).
    pub attention: bool,
    /// Whether the thread is marked unread.
    pub unread: bool,
    /// Harness presence on the loaded thread.
    pub presence: HarnessPresence,
    /// Whether the thread has a non-empty draft.
    pub dirty: bool,
}

/// Ordered open tabs with active selection and most-recently-used order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tabs {
    open: Vec<ThreadKey>,
    active: Option<ThreadKey>,
    mru: Vec<ThreadKey>,
    pending: BTreeSet<ThreadKey>,
}

impl Tabs {
    /// Empty tab strip.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            open: Vec::new(),
            active: None,
            mru: Vec::new(),
            pending: BTreeSet::new(),
        }
    }

    /// Open tabs in strip order.
    #[must_use]
    pub fn open(&self) -> &[ThreadKey] {
        &self.open
    }

    /// Currently active tab.
    #[must_use]
    pub const fn active(&self) -> Option<&ThreadKey> {
        self.active.as_ref()
    }

    /// Number of open tabs.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.open.len()
    }

    /// Whether no tab is open.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    /// Whether `key` is open.
    #[must_use]
    pub fn contains(&self, key: &ThreadKey) -> bool {
        self.open.contains(key)
    }

    fn touch(&mut self, key: &ThreadKey) {
        self.active = Some(key.clone());
        self.mru.retain(|candidate| candidate != key);
        self.mru.insert(0, key.clone());
    }

    /// Opens `key` or focuses it when already open. Returns true when a new tab
    /// was added.
    pub fn open_or_focus(&mut self, key: &ThreadKey) -> bool {
        let opened = if self.open.contains(key) {
            false
        } else {
            self.open.push(key.clone());
            true
        };
        self.touch(key);
        opened
    }

    /// Focuses an already-open tab.
    pub fn focus(&mut self, key: &ThreadKey) -> bool {
        if !self.open.contains(key) {
            return false;
        }
        self.touch(key);
        true
    }

    /// Keeps every tab open but activates none, as on the new-thread screen.
    pub fn deactivate(&mut self) {
        self.active = None;
    }

    fn remove_tab(&mut self, key: &ThreadKey) -> bool {
        let Some(index) = self.open.iter().position(|open| open == key) else {
            return false;
        };
        self.open.remove(index);
        self.mru.retain(|candidate| candidate != key);
        let _removed_pending = self.pending.remove(key);
        if self.active.as_ref() == Some(key) {
            self.active = self
                .mru
                .iter()
                .find(|candidate| self.open.contains(candidate))
                .cloned()
                .or_else(|| {
                    if self.open.is_empty() {
                        None
                    } else {
                        self.open.get(index.min(self.open.len() - 1)).cloned()
                    }
                });
        }
        true
    }

    /// Closes `key` and, when it was active, falls back to the most recently
    /// used remaining tab.
    pub fn close(&mut self, key: &ThreadKey) -> bool {
        self.remove_tab(key)
    }

    /// Closes every open tab except `keep`, activating `keep`. Returns the
    /// closed keys in strip order, or an empty list when `keep` is not open.
    pub fn close_others(&mut self, keep: &ThreadKey) -> Vec<ThreadKey> {
        if !self.open.contains(keep) {
            return Vec::new();
        }
        let closed: Vec<ThreadKey> = self
            .open
            .iter()
            .filter(|candidate| *candidate != keep)
            .cloned()
            .collect();
        self.open.retain(|candidate| candidate == keep);
        self.mru.retain(|candidate| candidate == keep);
        self.pending.retain(|candidate| candidate == keep);
        if self.mru.is_empty() {
            self.mru.push(keep.clone());
        }
        self.active = Some(keep.clone());
        closed
    }

    fn cycle(&mut self, forward: bool) -> Option<&ThreadKey> {
        if self.open.is_empty() {
            self.active = None;
            return None;
        }
        let len = self.open.len();
        let next = match self
            .open
            .iter()
            .position(|open| Some(open) == self.active.as_ref())
        {
            Some(index) if forward => (index + 1) % len,
            Some(index) => (index + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        };
        let key = self.open[next].clone();
        self.touch(&key);
        self.active.as_ref()
    }

    /// Activates the next tab, wrapping around.
    #[expect(
        clippy::should_implement_trait,
        reason = "tab cycling is a stateful strip operation, not an iterator"
    )]
    pub fn next(&mut self) -> Option<&ThreadKey> {
        self.cycle(true)
    }

    /// Activates the previous tab, wrapping around.
    pub fn prev(&mut self) -> Option<&ThreadKey> {
        self.cycle(false)
    }

    /// Activates the tab at `index` in strip order.
    pub fn select_index(&mut self, index: usize) -> Option<&ThreadKey> {
        let key = self.open.get(index)?.clone();
        self.touch(&key);
        self.active.as_ref()
    }

    /// Marks an open tab as pending until its thread appears in `fleet`.
    pub fn mark_pending(&mut self, key: &ThreadKey) {
        if self.open.contains(key) {
            let _inserted = self.pending.insert(key.clone());
        }
    }

    /// Clears the pending-open exemption for `key`.
    pub fn resolve_pending(&mut self, key: &ThreadKey) {
        let _removed = self.pending.remove(key);
    }

    /// Drops tabs whose thread no longer exists in `fleet`. Tabs for
    /// environments that have not produced a snapshot yet and tabs explicitly
    /// marked pending are kept. Returns the removed keys in strip order.
    pub fn prune(&mut self, fleet: &FleetState) -> Vec<ThreadKey> {
        self.pending
            .retain(|key| fleet.summary(key).is_none() && fleet.thread(key).is_none());
        let missing: Vec<ThreadKey> = self
            .open
            .iter()
            .filter(|key| !self.pending.contains(*key) && is_missing(fleet, key))
            .cloned()
            .collect();
        for key in &missing {
            let _removed = self.remove_tab(key);
        }
        missing
    }

    /// Metadata for every open tab in strip order.
    #[must_use]
    pub fn views(&self, fleet: &FleetState, drafts: &Drafts) -> Vec<TabView> {
        let multi_env = fleet.envs().len() > 1;
        self.open
            .iter()
            .map(|key| Self::tab_view(key, fleet, drafts, multi_env))
            .collect()
    }

    /// Metadata for one open tab.
    #[must_use]
    pub fn view(&self, key: &ThreadKey, fleet: &FleetState, drafts: &Drafts) -> Option<TabView> {
        if !self.open.contains(key) {
            return None;
        }
        Some(Self::tab_view(key, fleet, drafts, fleet.envs().len() > 1))
    }

    fn tab_view(key: &ThreadKey, fleet: &FleetState, drafts: &Drafts, multi_env: bool) -> TabView {
        let env = fleet.env(&key.env);
        let summary = env.and_then(|env| env.workspace.thread_summary(&key.id));
        let loaded = env.and_then(|env| env.workspace.thread(&key.id));
        let status = fleet.status(key).unwrap_or(ThreadStatus::Idle);
        let title = summary.map_or_else(
            || short_thread_id(&key.id),
            |summary| {
                let title = summary.title.trim();
                if title.is_empty() {
                    short_thread_id(&summary.id)
                } else {
                    title.to_owned()
                }
            },
        );
        let unread = summary.is_some_and(|summary| summary.unread);
        let presence = loaded.map_or(HarnessPresence::Closed, |view| view.detail().presence);
        let attention = matches!(status, ThreadStatus::WaitingQuestion | ThreadStatus::Error);
        TabView {
            key: key.clone(),
            title,
            env_badge: multi_env.then(|| format!("@{}", key.env)),
            status,
            attention,
            unread,
            presence,
            dirty: drafts.has_draft(&DraftTarget::Thread(key.clone())),
        }
    }
}

fn is_missing(fleet: &FleetState, key: &ThreadKey) -> bool {
    let Some(env) = fleet.env(&key.env) else {
        return true;
    };
    if env.workspace.snapshot().is_none() {
        return false;
    }
    env.workspace.thread_summary(&key.id).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mru_close_fallback_prefers_recently_used_tab() {
        let env = viz_client::EnvId::local();
        let first = ThreadKey::new(env.clone(), viz_protocol::ThreadId::new());
        let second = ThreadKey::new(env.clone(), viz_protocol::ThreadId::new());
        let third = ThreadKey::new(env, viz_protocol::ThreadId::new());
        let mut tabs = Tabs::new();
        assert!(tabs.open_or_focus(&first));
        assert!(tabs.open_or_focus(&second));
        assert!(tabs.open_or_focus(&third));
        assert!(tabs.focus(&first));
        assert_eq!(tabs.active(), Some(&first));
        assert!(tabs.close(&first));
        assert_eq!(tabs.active(), Some(&third));
        assert_eq!(tabs.open(), &[second.clone(), third.clone()]);
    }
}
