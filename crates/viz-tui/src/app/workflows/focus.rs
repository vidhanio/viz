//! Thread focus, search jumps, metadata/delete/fork completions, and focus
//! scrolling helpers.

use viz_app::{
    FleetState, ThreadKey,
    protocol::{ThreadDeleted, ThreadSummary},
};

use super::{
    super::{App, Focus, connected},
    PendingFocus,
};
use crate::{
    Effect, Geometry,
    dialog::{Dialog, SearchHitRow},
    effect::MetadataChange,
    msg::HistoryOutcome,
};

impl App {
    pub(crate) fn switched(
        &mut self,
        previous: Option<&ThreadKey>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let active = self.active().cloned();
        if let Some(key) = &active {
            self.env = key.env.clone();
        }
        self.focus = Focus::Composer;
        self.workflow.focus = None;
        self.composer_touched = false;
        self.scroll = 0;
        self.context_scroll = 0;
        self.selected_entry = None;
        self.popup = None;
        self.dismissed_popup = None;
        let mut effects = vec![Effect::Restore];
        if previous != active.as_ref() {
            if let Some(previous) = previous {
                self.workflow.unread_clearing.remove(previous);
            }
            if let Some(key) = &active {
                self.workflow.unread_clearing.remove(key);
                self.workflow.manual_unread.remove(key);
                self.clear_unread_on_focus(key, fleet, &mut effects);
            }
        }
        self.clamp_sidebar_index(fleet);
        effects
    }

    pub(crate) fn jump_to_search_hit(
        &mut self,
        row: SearchHitRow,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let key = row.key();
        let previous = self.active().cloned();
        let opened = self.tabs.open_or_focus(&key);
        let mut effects = self.switched(previous.as_ref(), fleet);
        self.selected_entry = Some(row.entry_id.clone());
        self.workflow.focus = Some(PendingFocus {
            key: key.clone(),
            entry_id: row.entry_id,
            entry_seq: row.entry_seq,
            history_requested: false,
        });
        if opened || fleet.thread(&key).is_none() {
            effects.push(Effect::Open(key.clone()));
        }
        self.refresh_bot_timers(fleet, &mut effects, true);
        effects.extend(self.check_pending_focus(fleet));
        effects
    }

    pub(crate) fn check_pending_focus(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(pending) = self.workflow.focus.clone() else {
            return vec![];
        };
        if self.active() != Some(&pending.key) {
            return vec![];
        }
        let Some(view) = fleet.thread(&pending.key) else {
            return vec![];
        };
        if view
            .entries()
            .iter()
            .any(|entry| entry.id == pending.entry_id)
        {
            return vec![];
        }
        let older_needed = view.has_more_older()
            && view
                .entries()
                .first()
                .is_none_or(|first| pending.entry_seq < first.seq);
        if older_needed {
            if pending.history_requested {
                return vec![];
            }
            if let Some(focus) = self.workflow.focus.as_mut() {
                focus.history_requested = true;
            }
            return vec![Effect::LoadHistory {
                key: pending.key,
                target: pending.entry_id,
                entry_seq: pending.entry_seq,
            }];
        }
        self.workflow.focus = None;
        self.notice = "search match is no longer in the loaded transcript".into();
        vec![]
    }

    pub(crate) fn apply_focus_geometry(&mut self, geometry: &Geometry) {
        let Some(scroll) = geometry.focus_scroll else {
            return;
        };
        let Some(pending) = self.workflow.focus.as_ref() else {
            return;
        };
        if self.active() != Some(&pending.key) {
            return;
        }
        let entry_id = pending.entry_id.clone();
        self.scroll = scroll;
        self.selected_entry = Some(entry_id);
        self.workflow.focus = None;
    }

    pub(crate) fn clear_unread_on_focus(
        &mut self,
        key: &ThreadKey,
        fleet: &FleetState,
        effects: &mut Vec<Effect>,
    ) {
        if !connected(fleet, &key.env) {
            self.workflow.unread_clearing.remove(key);
            return;
        }
        if self.workflow.manual_unread.contains(key) {
            return;
        }
        let unread = Self::thread_unread(fleet, key);
        if !unread {
            self.workflow.unread_clearing.remove(key);
            return;
        }
        if self.workflow.unread_clearing.insert(key.clone()) {
            effects.push(Effect::UpdateMetadata {
                key: key.clone(),
                change: MetadataChange::AutoRead,
            });
        }
    }

    pub(crate) fn close_tab_by_key(&mut self, key: &ThreadKey, fleet: &FleetState) -> Vec<Effect> {
        if !self.tabs.contains(key) {
            return vec![];
        }
        let was_active = self.active() == Some(key);
        let _closed = self.tabs.close(key);
        let _removed_pending = self.pending_open_tabs.remove(key);
        self.steering.remove(key);
        self.expanded.remove(key);
        self.workflow.unread_clearing.remove(key);
        self.workflow.manual_unread.remove(key);
        if self
            .workflow
            .focus
            .as_ref()
            .is_some_and(|pending| &pending.key == key)
        {
            self.workflow.focus = None;
        }
        if was_active {
            self.selected_entry = None;
        }
        let mut effects = Vec::new();
        if was_active {
            effects.extend(self.switched(Some(key), fleet));
        }
        effects.push(Effect::Close(key.clone()));
        effects
    }

    pub(crate) fn search_results(
        &mut self,
        request_id: u64,
        result: Result<Vec<SearchHitRow>, String>,
        warning: Option<String>,
    ) -> Vec<Effect> {
        if let Some(Dialog::Search(search)) = self.dialogs.current() {
            let _applied = search.install(request_id, result, warning);
        }
        vec![]
    }

    pub(crate) fn usage_refreshed(
        &mut self,
        request_id: u64,
        result: Result<(), String>,
    ) -> Vec<Effect> {
        let error = if let Some(Dialog::Usage(usage)) = self.dialogs.current() {
            if usage.finish(request_id, result) {
                usage.error.clone()
            } else {
                None
            }
        } else {
            None
        };
        if let Some(error) = error {
            self.notice = format!("usage refresh: {error}");
        }
        vec![]
    }

    pub(crate) fn usage_scroll_limit(&self, fleet: &FleetState) -> usize {
        let Some(Dialog::Usage(usage)) = self.dialogs.top() else {
            return 0;
        };
        let rows = usage.content_rows(fleet);
        let visible = crate::view::usage_visible_rows(self.geometry.area, rows);
        rows.saturating_sub(visible)
    }

    pub(crate) fn history_loaded(
        &mut self,
        key: &ThreadKey,
        target: &viz_app::protocol::EntryId,
        outcome: Result<HistoryOutcome, String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let Some(pending) = self.workflow.focus.clone() else {
            return vec![];
        };
        if &pending.key != key || &pending.entry_id != target {
            return vec![];
        }
        match outcome {
            Ok(HistoryOutcome::Found) => {
                if let Some(focus) = self.workflow.focus.as_mut() {
                    focus.history_requested = false;
                }
                self.check_pending_focus(fleet)
            }
            Ok(HistoryOutcome::Exhausted) => {
                self.workflow.focus = None;
                self.notice = "search match is no longer in the loaded transcript".into();
                vec![]
            }
            Ok(HistoryOutcome::PageLimit) => {
                self.workflow.focus = None;
                self.notice = "search match is beyond the history loading limit".into();
                vec![]
            }
            Err(error) => {
                self.workflow.focus = None;
                self.notice = format!("load history: {error}");
                vec![]
            }
        }
    }

    pub(crate) fn metadata_updated(
        &mut self,
        key: &ThreadKey,
        change: &MetadataChange,
        result: Result<ThreadSummary, String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match change {
            MetadataChange::SetUnread(true) => {
                self.workflow.unread_clearing.remove(key);
                if result.is_err() {
                    self.workflow.manual_unread.remove(key);
                }
            }
            MetadataChange::SetUnread(false) => {
                self.workflow.unread_clearing.remove(key);
                self.workflow.manual_unread.remove(key);
            }
            MetadataChange::AutoRead => {
                if result.is_ok() && !Self::thread_unread(fleet, key) {
                    self.workflow.unread_clearing.remove(key);
                }
            }
            MetadataChange::Rename { .. } | MetadataChange::Archive | MetadataChange::Unarchive => {
            }
        }
        match result {
            Ok(_summary) => {
                self.complete_metadata_notice(change);
                if matches!(change, MetadataChange::Archive) {
                    return self.close_tab_by_key(key, fleet);
                }
                vec![]
            }
            Err(error) => {
                let label = Self::metadata_error_label(change);
                self.notice = format!("{label}: {error}");
                vec![]
            }
        }
    }

    pub(crate) fn thread_deleted(
        &mut self,
        key: ThreadKey,
        result: Result<ThreadDeleted, String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match result {
            Ok(outcome) => {
                self.notice = match outcome {
                    ThreadDeleted::NoWorktree => "thread deleted".into(),
                    ThreadDeleted::Removed { .. } => "thread deleted · worktree removed".into(),
                    ThreadDeleted::Kept { reason, .. } => {
                        format!("thread deleted · worktree kept: {reason}")
                    }
                };
                let was_active = self.active() == Some(&key);
                let previous = was_active.then(|| key.clone());
                let existed = self.tabs.close(&key);
                let _removed_pending = self.pending_open_tabs.remove(&key);
                self.steering.remove(&key);
                self.expanded.remove(&key);
                self.workflow.unread_clearing.remove(&key);
                if self
                    .workflow
                    .focus
                    .as_ref()
                    .is_some_and(|pending| pending.key == key)
                {
                    self.workflow.focus = None;
                }
                if was_active {
                    self.selected_entry = None;
                }
                let mut effects = vec![Effect::ClearDraft { key: key.clone() }];
                if existed {
                    effects.push(Effect::Close(key));
                }
                if was_active {
                    effects.extend(self.switched(previous.as_ref(), fleet));
                }
                effects
            }
            Err(error) => {
                self.notice = format!("delete thread: {error}");
                vec![]
            }
        }
    }

    pub(crate) fn forked(
        &mut self,
        result: Result<ThreadKey, String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match result {
            Ok(key) => {
                self.notice = "thread forked".into();
                self.open(&key, fleet)
            }
            Err(error) => {
                self.notice = format!("fork: {error}");
                vec![]
            }
        }
    }

    #[must_use]
    pub(crate) fn pending_focus_entry(
        &self,
        key: &ThreadKey,
    ) -> Option<&viz_app::protocol::EntryId> {
        self.workflow
            .focus
            .as_ref()
            .filter(|pending| &pending.key == key)
            .map(|pending| &pending.entry_id)
    }

    pub(crate) fn prune_missing_tabs(&mut self, fleet: &FleetState) -> Vec<ThreadKey> {
        let missing = self
            .tabs
            .open()
            .iter()
            .filter(|key| !self.pending_open_tabs.contains(*key))
            .filter(|key| {
                let Some(env) = fleet.env(&key.env) else {
                    return true;
                };
                if env.workspace.snapshot().is_none() {
                    return false;
                }
                env.workspace.thread_summary(&key.id).is_none()
            })
            .cloned()
            .collect::<Vec<_>>();
        for key in &missing {
            let _closed = self.tabs.close(key);
        }
        missing
    }
}
