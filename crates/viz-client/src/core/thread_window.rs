//! Reconciliation of a bounded series of committed replay pages.
use std::collections::BTreeMap;

use viz_protocol::{Entry, EntryId, EntryPage, ThreadChange, ThreadSnapshot, ThreadState};

pub struct ThreadReplay {
    entries: BTreeMap<EntryId, Entry>,
    state: ThreadState,
}

impl ThreadReplay {
    pub fn new(mut state: ThreadState) -> Self {
        state.live = None;
        Self {
            entries: BTreeMap::new(),
            state,
        }
    }

    pub fn apply(&mut self, changes: Vec<ThreadChange>) {
        for change in changes {
            match change {
                ThreadChange::Upsert(entries) => {
                    for entry in entries {
                        if self
                            .entries
                            .get(&entry.id)
                            .is_none_or(|old| old.rev < entry.rev)
                        {
                            self.entries.insert(entry.id, entry);
                        }
                    }
                }
                ThreadChange::State(state) => self.state = *state,
                ThreadChange::Live(_) | ThreadChange::Reset | ThreadChange::Cursor => {}
            }
        }
    }

    pub fn finish(&mut self) -> ThreadSnapshot {
        ThreadSnapshot {
            resumed: true,
            page: EntryPage {
                entries: std::mem::take(&mut self.entries).into_values().collect(),
                before: None,
                after: None,
            },
            state: self.state.clone(),
        }
    }
}
