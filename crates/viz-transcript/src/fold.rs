//! Pure folding of committed server entries, live ACP turn deltas, anchored
//! pagination splices, and lazily hydrated entries into [`Transcript`].

use std::collections::HashSet;

use viz_protocol::{
    Body, Compaction, Entry, EntryData, EntryId, EntryPage, LiveDelta, LiveTurn, Plan, PlanContent,
    Prompt, RunEnd, Segment, SessionMessageRecord, StopReason, TaskOutcome, TextKind, ThreadId,
    ToolCall, TranscriptEntry,
};

use super::{
    CompactionRow, EntryProvenance, LeadingPrefix, LiveEntryMeta, LiveToolOverlay, MediaRow,
    PlanRow, RunSummaryRow, SessionMessageRow, TaskResultRow, TextSegment, TimelineItem, ToolBadge,
    ToolProgress, ToolRow, Transcript, User, tool::project_tool,
};
use crate::present;

impl Transcript {
    /// Finds the displayed transcript row key for a committed search result.
    #[must_use]
    pub fn message_row(&self, entry: EntryId) -> Option<&str> {
        self.message_rows.get(&entry).map(String::as_str)
    }

    /// Monotonic revision of the committed item at `index`, bumped on creation
    /// and every in-place mutation (coalesced segment, prose or tool revision,
    /// `Plan`/`Compaction` revision, hydration, or abandonment).
    #[must_use]
    pub fn item_rev(&self, index: usize) -> u64 {
        self.item_revs.get(index).copied().unwrap_or(0)
    }

    /// Reactions on all entries presented together in this row.
    pub fn reactions(
        &self,
        item: &TimelineItem,
    ) -> impl Iterator<Item = &viz_protocol::EntryReaction> {
        self.reactions
            .get(item.key())
            .into_iter()
            .flat_map(|entries| entries.values().flatten())
    }

    fn update_reactions(&mut self, entry: &Entry) {
        let Some(&index) = self.entry_indices.get(&entry.id) else {
            return;
        };
        let key = self.items[index].key();
        if entry.reactions.is_empty() {
            if let Some(entries) = self.reactions.get_mut(key) {
                entries.remove(&entry.id);
                if entries.is_empty() {
                    self.reactions.remove(key);
                }
            }
        } else {
            self.reactions
                .entry(key.to_owned())
                .or_default()
                .insert(entry.id, entry.reactions.clone());
        }
        self.touch_item(index);
    }

    /// Stored revision of a loaded entry.
    #[must_use]
    pub fn entry_revision(&self, entry: EntryId) -> Option<u64> {
        self.has_entry(entry)
            .then(|| self.revisions.get(&entry).copied().unwrap_or(0))
    }

    /// Whether `entry` has already been folded into this transcript.
    #[must_use]
    pub fn has_entry(&self, entry: EntryId) -> bool {
        self.seen_entries.contains(&entry)
    }

    /// The newest unsettled tool call's title in the active turn, for status
    /// indicators.
    #[must_use]
    pub fn running_tool(&self) -> Option<&str> {
        for item in self.acp_partial.iter().rev() {
            if let TimelineItem::Tool(tool) = item
                && matches!(tool.status, ToolBadge::Pending | ToolBadge::Running)
            {
                return Some(tool.record.title.as_str());
            }
        }
        for item in self.items.iter().rev() {
            match item {
                TimelineItem::TurnEnd(_) => break,
                TimelineItem::Tool(tool)
                    if matches!(tool.status, ToolBadge::Pending | ToolBadge::Running) =>
                {
                    return Some(tool.record.title.as_str());
                }
                TimelineItem::User(_)
                | TimelineItem::Text { .. }
                | TimelineItem::Thinking { .. }
                | TimelineItem::Tool(_)
                | TimelineItem::Plan(_)
                | TimelineItem::Compaction(_)
                | TimelineItem::Media(_)
                | TimelineItem::SessionMessage(_)
                | TimelineItem::Continued { .. }
                | TimelineItem::TurnStatus { .. }
                | TimelineItem::TaskResult(_)
                | TimelineItem::Notice { .. } => {}
            }
        }
        None
    }

    /// The latest assistant prose or settled run answer in the transcript.
    #[must_use]
    pub fn last_answer(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            TimelineItem::Text { text, .. } if !text.is_empty() => Some(text.as_str()),
            TimelineItem::TurnEnd(run) if !run.answer.is_empty() => Some(run.answer.as_str()),
            TimelineItem::User(_)
            | TimelineItem::Text { .. }
            | TimelineItem::Thinking { .. }
            | TimelineItem::Tool(_)
            | TimelineItem::Plan(_)
            | TimelineItem::Compaction(_)
            | TimelineItem::Media(_)
            | TimelineItem::SessionMessage(_)
            | TimelineItem::Continued { .. }
            | TimelineItem::TurnStatus { .. }
            | TimelineItem::TaskResult(_)
            | TimelineItem::Notice { .. }
            | TimelineItem::TurnEnd(_) => None,
        })
    }

    /// Iterates `(entry_id, full_bytes)` for every committed item whose wire
    /// projection was trimmed and can be hydrated over the content plane.
    pub fn partial_entries(&self) -> impl Iterator<Item = (EntryId, u64)> + '_ {
        self.items.iter().filter_map(TimelineItem::partial_entry)
    }

    /// Increments [`Self::committed_full_rev`] after a reset, prepend, or
    /// in-place mutation of committed history.
    pub const fn bump_committed_full_rev(&mut self) {
        self.committed_full_rev = self.committed_full_rev.wrapping_add(1);
    }

    /// Increments [`Self::committed_append_rev`] after appending committed
    /// entries strictly to the tail.
    pub const fn bump_committed_append_rev(&mut self) {
        self.committed_append_rev = self.committed_append_rev.wrapping_add(1);
    }

    /// Increments [`Self::live_rev`] after mutating the live ACP tail.
    pub const fn bump_live_rev(&mut self) {
        self.live_rev = self.live_rev.wrapping_add(1);
    }

    fn alloc_item_rev(&mut self) -> u64 {
        let rev = self.next_item_rev;
        self.next_item_rev = rev.wrapping_add(1).max(1);
        rev
    }

    fn push_item(&mut self, item: TimelineItem) -> usize {
        let rev = self.alloc_item_rev();
        let index = self.items.len();
        self.items.push(item);
        self.item_revs.push(rev);
        index
    }

    fn touch_item(&mut self, index: usize) {
        let rev = self.alloc_item_rev();
        if let Some(slot) = self.item_revs.get_mut(index) {
            *slot = rev;
        }
    }

    /// Applies an incremental [`LiveDelta`] directly to [`Self::acp_partial`],
    /// appending text suffixes and updating only changed entries in place
    /// without re-projecting untouched tools or reallocating committed
    /// prefixes.
    pub fn apply_live_delta(&mut self, delta: LiveDelta) {
        let Some(turn) = delta.turn.filter(|turn| {
            !self.ended_run && self.acp_turn.as_ref().is_none_or(|active| active == turn)
        }) else {
            let overlays_changed = self.clear_live_tool_overlays();
            let tail_changed = !self.acp_partial.is_empty() || self.live_turn.is_some();
            if tail_changed {
                self.acp_partial.clear();
                self.live_meta.clear();
                self.live_turn = None;
            }
            if overlays_changed {
                self.bump_committed_full_rev();
            }
            if tail_changed || overlays_changed {
                self.bump_live_rev();
            }
            return;
        };

        let mut mutated = false;
        if self.live_turn.as_deref() != Some(turn.as_str()) {
            mutated |= self.clear_live_tool_overlays();
            self.acp_partial.clear();
            self.live_meta.clear();
            self.live_turn = Some(turn.clone());
        }

        if !delta.remove.is_empty() {
            let removing: HashSet<&str> = delta.remove.iter().map(String::as_str).collect();
            mutated |= self.clear_removed_live_tools(&removing);
            self.retain_live(|meta, _| !removing.contains(meta.wire_key.as_str()));
        }

        for patch in &delta.append {
            if let Some(idx) = self
                .live_meta
                .iter()
                .position(|meta| meta.wire_key == patch.key)
                && let TimelineItem::Text { text, ended_at, .. }
                | TimelineItem::Thinking { text, ended_at, .. } = &mut self.acp_partial[idx]
            {
                text.push_str(&patch.text);
                if patch.ended_at.is_some() {
                    *ended_at = patch.ended_at;
                }
            }
        }

        for entry in &delta.upsert {
            mutated |= self.upsert_live_entry(&turn, entry);
        }

        self.sort_live_entries();
        self.refresh_leading_live_text_prefix();
        if mutated {
            self.bump_committed_full_rev();
        }
        self.bump_live_rev();
    }

    /// Replaces the live uncommitted ACP tail from a full [`LiveTurn`]
    /// snapshot (used on initial watch snapshot and scene fixtures).
    pub fn sync_acp(&mut self, live: Option<&LiveTurn>) {
        let mut mutated = self.clear_live_tool_overlays();
        self.acp_partial.clear();
        self.live_meta.clear();
        let Some(live) = live.filter(|live| {
            !self.ended_run && self.acp_turn.as_ref().is_none_or(|turn| turn == &live.turn)
        }) else {
            self.live_turn = None;
            if mutated {
                self.bump_committed_full_rev();
            }
            self.bump_live_rev();
            return;
        };
        self.live_turn = Some(live.turn.clone());
        for entry in &live.entries {
            mutated |= self.upsert_live_entry(&live.turn, entry);
        }
        self.sort_live_entries();
        self.refresh_leading_live_text_prefix();
        if mutated {
            self.bump_committed_full_rev();
        }
        self.bump_live_rev();
    }

    /// Prunes live entries that were superseded by newly committed entries in
    /// [`Self::items`], merging live terminal progress into open committed
    /// tools, and updates any merged committed-text prefix. Returns whether a
    /// committed tool changed.
    fn reconcile_live_after_commit(&mut self) -> bool {
        if self.acp_partial.is_empty() {
            return false;
        }
        if self.ended_run
            || self
                .acp_turn
                .as_ref()
                .zip(self.live_turn.as_ref())
                .is_some_and(|(active, live)| active != live)
        {
            let mutated = self.clear_live_tool_overlays();
            self.acp_partial.clear();
            self.live_meta.clear();
            self.live_turn = None;
            self.bump_live_rev();
            return mutated;
        }
        let live_tools = self.prune_superseded_live();
        self.refresh_leading_live_text_prefix();
        let mut mutated = false;
        for (wire_key, record) in live_tools {
            mutated |= self.update_live_tool(&wire_key, &record);
        }
        mutated
    }

    /// Drops live entries whose committed rows are loaded, collecting any
    /// committed tool snapshots whose terminal progress must be merged.
    fn prune_superseded_live(&mut self) -> Vec<(String, ToolCall)> {
        let committed_text = self.acp_text_index;
        let committed_tools = &self.committed_turn_tools;
        let mut live_tools = Vec::new();
        let mut keep = 0usize;
        for i in 0..self.acp_partial.len() {
            let remove = match &self.acp_partial[i] {
                TimelineItem::Text { .. } | TimelineItem::Thinking { .. } => committed_text
                    .is_some_and(|committed| {
                        text_index(&self.live_meta[i].wire_key).is_none_or(|idx| idx <= committed)
                    }),
                TimelineItem::Tool(tool) => {
                    if committed_tools.contains_key(&tool.record.id) {
                        live_tools.push((self.live_meta[i].wire_key.clone(), tool.record.clone()));
                        true
                    } else {
                        false
                    }
                }
                TimelineItem::SessionMessage(message) => {
                    self.items[self.acp_start..].iter().any(|item| {
                        matches!(
                            item,
                            TimelineItem::SessionMessage(committed) if committed.id == message.id
                        )
                    })
                }
                TimelineItem::User(_)
                | TimelineItem::Plan(_)
                | TimelineItem::Compaction(_)
                | TimelineItem::Media(_)
                | TimelineItem::Continued { .. }
                | TimelineItem::TurnStatus { .. }
                | TimelineItem::TaskResult(_)
                | TimelineItem::Notice { .. }
                | TimelineItem::TurnEnd(_) => false,
            };
            if !remove {
                if keep != i {
                    self.acp_partial.swap(keep, i);
                    self.live_meta.swap(keep, i);
                }
                keep += 1;
            }
        }
        if keep != self.acp_partial.len() {
            self.acp_partial.truncate(keep);
            self.live_meta.truncate(keep);
            self.bump_live_rev();
        }
        live_tools
    }

    /// Layers live terminal progress over an open committed tool and updates
    /// its row for display without losing the committed snapshot underneath.
    fn update_live_tool(&mut self, wire_key: &str, record: &ToolCall) -> bool {
        let Some(&entry_id) = self.committed_turn_tools.get(&record.id) else {
            return false;
        };
        let Some(&index) = self.entry_indices.get(&entry_id) else {
            return false;
        };
        let Some(TimelineItem::Tool(tool)) = self.items.get(index) else {
            return false;
        };
        if !matches!(tool.status, ToolBadge::Pending | ToolBadge::Running) {
            return false;
        }
        let base = self.live_tool_overlays.get(&entry_id).map_or_else(
            || ToolProgress::of(&tool.record),
            |overlay| overlay.base.clone(),
        );
        let current = ToolProgress::of(&tool.record);
        let live = ToolProgress::of(record);
        let displayed = base.merged_with(&live);
        if displayed == current && !self.live_tool_overlays.contains_key(&entry_id) {
            return false;
        }
        let overlay = self
            .live_tool_overlays
            .entry(entry_id)
            .or_insert_with(|| LiveToolOverlay {
                wire_key: wire_key.to_owned(),
                base: base.clone(),
                live: live.clone(),
            });
        wire_key.clone_into(&mut overlay.wire_key);
        overlay.live = live;
        if displayed == current {
            return false;
        }
        self.write_tool_progress(index, &displayed)
    }

    /// Writes a tool row's terminal-output projection, reporting a mutation.
    fn write_tool_progress(&mut self, index: usize, progress: &ToolProgress) -> bool {
        {
            let Some(TimelineItem::Tool(tool)) = self.items.get_mut(index) else {
                return false;
            };
            if ToolProgress::of(&tool.record) == *progress {
                return false;
            }
            progress.apply_to(&mut tool.record);
            let was_abandoned = tool.status == ToolBadge::Abandoned;
            let provenance = tool.provenance;
            let key = tool.key.clone();
            let mut updated = project_tool(None, &tool.record, provenance);
            updated.key = key;
            if was_abandoned && matches!(updated.status, ToolBadge::Pending | ToolBadge::Running) {
                updated.status = ToolBadge::Abandoned;
            }
            **tool = updated;
        }
        self.touch_item(index);
        true
    }

    /// Drops one live overlay and restores its committed tool terminals.
    fn restore_live_tool_overlay(&mut self, entry_id: EntryId) -> bool {
        let Some(overlay) = self.live_tool_overlays.remove(&entry_id) else {
            return false;
        };
        let Some(&index) = self.entry_indices.get(&entry_id) else {
            return false;
        };
        self.write_tool_progress(index, &overlay.base)
    }

    /// Drops every live tool overlay, restoring committed tool terminals.
    fn clear_live_tool_overlays(&mut self) -> bool {
        let ids: Vec<EntryId> = self.live_tool_overlays.keys().copied().collect();
        let mut mutated = false;
        for id in ids {
            mutated |= self.restore_live_tool_overlay(id);
        }
        mutated
    }

    /// Drops overlays whose live wire keys left the live turn.
    fn clear_removed_live_tools(&mut self, removing: &HashSet<&str>) -> bool {
        let ids: Vec<EntryId> = self
            .live_tool_overlays
            .iter()
            .filter(|(_, overlay)| removing.contains(overlay.wire_key.as_str()))
            .map(|(&id, _)| id)
            .collect();
        let mut mutated = false;
        for id in ids {
            mutated |= self.restore_live_tool_overlay(id);
        }
        mutated
    }

    /// Updates a saved committed base after a committed tool update or
    /// hydration, then re-applies its live terminal overlay if still open.
    fn sync_tool_overlay_after_commit(&mut self, entry_id: EntryId, index: usize) -> bool {
        let Some(overlay) = self.live_tool_overlays.get(&entry_id) else {
            return false;
        };
        let Some(TimelineItem::Tool(tool)) = self.items.get(index) else {
            return false;
        };
        if !matches!(tool.status, ToolBadge::Pending | ToolBadge::Running) {
            self.live_tool_overlays.remove(&entry_id);
            return false;
        }
        let live = overlay.live.clone();
        let base = ToolProgress::of(&tool.record);
        let displayed = base.merged_with(&live);
        let current = ToolProgress::of(&tool.record);
        if let Some(overlay) = self.live_tool_overlays.get_mut(&entry_id) {
            overlay.base = base;
        }
        if displayed == current {
            return false;
        }
        self.write_tool_progress(index, &displayed)
    }

    /// Re-applies saved overlays after a refold kept the same entry ids.
    fn reapply_live_tool_overlays(&mut self) -> bool {
        let ids: Vec<EntryId> = self.live_tool_overlays.keys().copied().collect();
        let mut mutated = false;
        for id in ids {
            if let Some(&index) = self.entry_indices.get(&id) {
                mutated |= self.sync_tool_overlay_after_commit(id, index);
            } else {
                self.live_tool_overlays.remove(&id);
            }
        }
        mutated
    }

    /// Enforces the invariant that only `acp_partial[0]` may carry a merged
    /// committed prefix, and only while `items.last()` is a matching committed
    /// text/thought segment of the same message; strips stale prefixes whenever
    /// another entry commits or sorts ahead of it.
    fn refresh_leading_live_text_prefix(&mut self) {
        for (item, meta) in self
            .acp_partial
            .iter_mut()
            .zip(self.live_meta.iter_mut())
            .skip(1)
        {
            strip_committed_prefix(item, meta);
        }
        let Some((first_item, first_meta)) =
            self.acp_partial.first_mut().zip(self.live_meta.first_mut())
        else {
            return;
        };
        let (kind, live_message) = match first_item {
            TimelineItem::Text { message, .. } => (TextKind::Text, message.as_str()),
            TimelineItem::Thinking { message, .. } => (TextKind::Thought, message.as_str()),
            TimelineItem::User(_)
            | TimelineItem::Tool(_)
            | TimelineItem::Plan(_)
            | TimelineItem::Compaction(_)
            | TimelineItem::Media(_)
            | TimelineItem::SessionMessage(_)
            | TimelineItem::Continued { .. }
            | TimelineItem::TurnStatus { .. }
            | TimelineItem::TaskResult(_)
            | TimelineItem::Notice { .. }
            | TimelineItem::TurnEnd(_) => return,
        };
        let Some(committed) =
            preceding_committed_text(&self.items, self.acp_start, kind, live_message)
        else {
            strip_committed_prefix(first_item, first_meta);
            return;
        };
        let (TimelineItem::Text {
            key,
            text,
            started_at,
            ..
        }
        | TimelineItem::Thinking {
            key,
            text,
            started_at,
            ..
        }) = first_item
        else {
            return;
        };
        if key == committed.key && first_meta.committed_prefix_len == committed.text.len() {
            return;
        }
        let live_tail = text[first_meta.committed_prefix_len.min(text.len())..].to_owned();
        text.clear();
        text.push_str(committed.text);
        first_meta.committed_prefix_len = committed.text.len();
        text.push_str(&live_tail);
        committed.key.clone_into(key);
        *started_at = committed.started_at.or(*started_at);
    }

    /// Upserts a streaming prose or thinking segment. Committed-prefix merging
    /// happens exclusively after sorting in
    /// [`Self::refresh_leading_live_text_prefix`].
    fn upsert_live_text(
        &mut self,
        entry: &TranscriptEntry,
        segment: &Segment,
        kind: TextKind,
        existing_idx: Option<usize>,
    ) {
        if self
            .acp_text_index
            .is_some_and(|committed| text_index(&entry.key).is_none_or(|index| index <= committed))
        {
            if let Some(idx) = existing_idx {
                self.acp_partial.remove(idx);
                self.live_meta.remove(idx);
            }
            return;
        }
        if let Some(idx) = existing_idx {
            let prefix_len = self.live_meta[idx].committed_prefix_len;
            self.live_meta[idx].order = entry.order;
            if apply_live_text(
                &mut self.acp_partial[idx],
                &entry.key,
                segment,
                prefix_len,
                kind,
            ) {
                return;
            }
            self.acp_partial[idx] =
                TimelineItem::from_segment(entry.key.clone(), segment.clone(), kind);
            self.live_meta[idx].committed_prefix_len = 0;
            return;
        }
        self.acp_partial.push(TimelineItem::from_segment(
            entry.key.clone(),
            segment.clone(),
            kind,
        ));
        self.live_meta.push(LiveEntryMeta {
            wire_key: entry.key.clone(),
            order: entry.order,
            committed_prefix_len: 0,
        });
    }

    fn upsert_live_entry(&mut self, turn: &str, entry: &TranscriptEntry) -> bool {
        let existing_idx = self
            .live_meta
            .iter()
            .position(|meta| meta.wire_key == entry.key);
        match &entry.body {
            Body::Text(segment) => {
                self.upsert_live_text(entry, segment, TextKind::Text, existing_idx);
            }
            Body::Thought(segment) => {
                self.upsert_live_text(entry, segment, TextKind::Thought, existing_idx);
            }
            Body::Tool(record) => {
                if self.committed_turn_tools.contains_key(&record.id) {
                    let mutated = self.update_live_tool(&entry.key, record);
                    if let Some(idx) = existing_idx {
                        self.acp_partial.remove(idx);
                        self.live_meta.remove(idx);
                    }
                    return mutated;
                }
                let parsed = TimelineItem::Tool(Box::new(project_tool(
                    Some(turn),
                    record,
                    EntryProvenance::Live,
                )));
                if let Some(idx) = existing_idx {
                    self.acp_partial[idx] = parsed;
                    self.live_meta[idx].order = entry.order;
                } else {
                    self.acp_partial.push(parsed);
                    self.live_meta.push(LiveEntryMeta {
                        wire_key: entry.key.clone(),
                        order: entry.order,
                        committed_prefix_len: 0,
                    });
                }
            }
            Body::Plan(plan) => self.upsert_live_plan(existing_idx, entry, plan),
            Body::Compaction(compaction) => {
                let item = TimelineItem::Compaction(CompactionRow::from_wire(
                    entry.key.clone(),
                    EntryProvenance::Live,
                    compaction,
                ));
                self.replace_or_push_live(existing_idx, entry, item);
            }
            Body::Media(media) => {
                let item = TimelineItem::Media(MediaRow::from_wire(
                    entry.key.clone(),
                    EntryProvenance::Live,
                    media,
                ));
                self.replace_or_push_live(existing_idx, entry, item);
            }
            Body::SessionMessage(message) => {
                self.upsert_live_session_message(existing_idx, entry, message);
            }
        }
        false
    }

    fn upsert_live_session_message(
        &mut self,
        existing_idx: Option<usize>,
        entry: &TranscriptEntry,
        message: &SessionMessageRecord,
    ) {
        let item = TimelineItem::SessionMessage(SessionMessageRow::from_wire(
            entry.key.clone(),
            EntryProvenance::Live,
            message,
        ));
        let existing = existing_idx.or_else(|| {
            self.acp_partial.iter().position(|existing| {
                matches!(
                    existing,
                    TimelineItem::SessionMessage(prev) if prev.id == message.id
                )
            })
        });
        self.replace_or_push_live(existing, entry, item);
    }

    fn upsert_live_plan(
        &mut self,
        existing_idx: Option<usize>,
        entry: &TranscriptEntry,
        plan: &Plan,
    ) {
        if matches!(plan.content, PlanContent::Removed) {
            let Some(target) = plan.id.as_deref() else {
                return;
            };
            self.retain_live(|_, item| !is_plan_with_id(item, target));
            return;
        }
        let item = TimelineItem::Plan(PlanRow::from_wire(
            entry.key.clone(),
            EntryProvenance::Live,
            plan,
        ));
        self.replace_or_push_live(existing_idx, entry, item);
    }

    fn replace_or_push_live(
        &mut self,
        existing_idx: Option<usize>,
        entry: &TranscriptEntry,
        item: TimelineItem,
    ) {
        if let Some(idx) = existing_idx {
            self.acp_partial[idx] = item;
            self.live_meta[idx].order = entry.order;
        } else {
            self.acp_partial.push(item);
            self.live_meta.push(LiveEntryMeta {
                wire_key: entry.key.clone(),
                order: entry.order,
                committed_prefix_len: 0,
            });
        }
    }

    fn retain_live(&mut self, mut keep: impl FnMut(&LiveEntryMeta, &TimelineItem) -> bool) {
        let mut i = 0usize;
        while i < self.acp_partial.len() {
            if keep(&self.live_meta[i], &self.acp_partial[i]) {
                i += 1;
            } else {
                self.acp_partial.remove(i);
                self.live_meta.remove(i);
            }
        }
    }

    fn sort_live_entries(&mut self) {
        if self.acp_partial.len() <= 1 {
            return;
        }
        let sorted = self
            .live_meta
            .windows(2)
            .all(|pair| pair[0].order <= pair[1].order);
        if sorted {
            return;
        }
        let mut paired: Vec<(LiveEntryMeta, TimelineItem)> = self
            .live_meta
            .drain(..)
            .zip(self.acp_partial.drain(..))
            .collect();
        paired.sort_by_key(|(meta, _)| meta.order);
        for (meta, item) in paired {
            self.live_meta.push(meta);
            self.acp_partial.push(item);
        }
    }

    /// Committed items excluding a trailing text item already merged into
    /// [`Self::acp_partial`].
    #[must_use]
    pub fn displayed_history(&self) -> &[TimelineItem] {
        if self
            .items
            .last()
            .zip(self.acp_partial.first())
            .is_some_and(|(last, first)| last.key() == first.key())
        {
            &self.items[..self.items.len() - 1]
        } else {
            &self.items
        }
    }

    /// Builds a transcript projection from a sequence of entries and an
    /// optional cursor for older history.
    #[must_use]
    pub fn from_entries<'a>(
        entries: impl IntoIterator<Item = &'a Entry>,
        before: Option<EntryId>,
    ) -> Self {
        let mut transcript = Self {
            committed_full_rev: 1,
            before,
            ..Self::default()
        };
        transcript.append(entries);
        transcript
    }

    /// Appends committed server entries to the transcript in order, skipping
    /// any entry ids already folded and reconciling the live ACP tail without
    /// dropping unaffected live entries.
    pub fn append<'a>(&mut self, entries: impl IntoIterator<Item = &'a Entry>) {
        let mut appended = false;
        let mut mutated_existing = false;
        for entry in entries {
            let pending = self.older_upserts.remove(&entry.id);
            let entry = pending
                .as_ref()
                .filter(|pending| pending.rev > entry.rev)
                .unwrap_or(entry);
            if let Some(mutated) = self.apply_revision_change(entry) {
                if mutated {
                    appended = true;
                    mutated_existing = true;
                }
                continue;
            }
            if !self.seen_entries.insert(entry.id) {
                continue;
            }
            self.last_seq = Some(self.last_seq.map_or(entry.seq, |last| last.max(entry.seq)));
            appended = true;
            mutated_existing |= self.fold_entry(entry);
            if !entry.reactions.is_empty() {
                self.update_reactions(entry);
            }
        }
        if appended {
            mutated_existing |= self.reconcile_live_after_commit();
            if mutated_existing {
                self.bump_committed_full_rev();
            } else {
                self.bump_committed_append_rev();
            }
        }
    }

    /// Applies a newer revision of an already-folded or out-of-order entry.
    ///
    /// Returns `None` when the entry still has to be folded normally, and
    /// `Some(mutated)` when it was consumed here, where `mutated` reports an
    /// in-place prose, tool, compaction, or reaction update.
    fn apply_revision_change(&mut self, entry: &Entry) -> Option<bool> {
        if entry.rev == 0 {
            return None;
        }
        if !self.has_entry(entry.id) {
            if self.last_seq.is_some_and(|last| entry.seq < last) {
                let staged = self
                    .older_upserts
                    .entry(entry.id)
                    .or_insert_with(|| entry.clone());
                if staged.rev < entry.rev {
                    *staged = entry.clone();
                }
                return Some(false);
            }
            self.revisions.insert(entry.id, entry.rev);
            return None;
        }
        let revision = self.revisions.entry(entry.id).or_default();
        if *revision >= entry.rev {
            return Some(false);
        }
        *revision = entry.rev;
        self.update_leading_raw(entry);
        self.update_revised_item(entry);
        self.update_reactions(entry);
        Some(true)
    }

    fn update_leading_raw(&mut self, entry: &Entry) {
        let Some(raw) = self.leading_raw.iter_mut().find(|raw| raw.id == entry.id) else {
            return;
        };
        match &entry.data {
            EntryData::Transcript(TranscriptEntry {
                body: Body::Tool(_) | Body::Text(_) | Body::Thought(_) | Body::Compaction(_),
                ..
            }) => raw.clone_from(entry),
            EntryData::Transcript(_)
            | EntryData::Prompt { .. }
            | EntryData::Run(_)
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => {
                // Preserve hydrated content across a reaction-only revision.
                raw.rev = entry.rev;
                raw.reactions.clone_from(&entry.reactions);
            }
        }
    }

    fn update_revised_item(&mut self, entry: &Entry) {
        match &entry.data {
            EntryData::Transcript(TranscriptEntry {
                body: Body::Tool(record),
                ..
            }) => self.update_tool(entry.id, record, entry.full),
            EntryData::Transcript(TranscriptEntry {
                key,
                body: Body::Text(segment),
                ..
            }) => self.update_text(entry.id, key, segment, TextKind::Text),
            EntryData::Transcript(TranscriptEntry {
                key,
                body: Body::Thought(segment),
                ..
            }) => self.update_text(entry.id, key, segment, TextKind::Thought),
            EntryData::Transcript(TranscriptEntry {
                body: Body::Compaction(compaction),
                ..
            }) => self.update_compaction(entry.id, entry.full, compaction),
            EntryData::Transcript(_)
            | EntryData::Prompt { .. }
            | EntryData::Run(_)
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => {}
        }
    }

    /// Applies revisions to an independently paged window. Entries beyond the
    /// window keep their revision until a page contains their original row.
    pub fn revise(&mut self, entries: &[Entry]) {
        for entry in entries.iter().filter(|entry| entry.rev > 0) {
            if self.has_entry(entry.id) {
                self.append(std::iter::once(entry));
            } else {
                let pending = self
                    .older_upserts
                    .entry(entry.id)
                    .or_insert_with(|| entry.clone());
                if pending.rev < entry.rev {
                    *pending = entry.clone();
                }
            }
        }
    }

    /// Splices an older [`EntryPage`] (`EntryAnchor::Before`) in front of the
    /// loaded transcript without re-folding existing complete turns
    /// or discarding hydrated entries.
    ///
    /// When the existing window began mid-turn (only possible if a single turn
    /// exceeded page budget), only that leading incomplete turn's raw entries
    /// are re-folded together with `page`. When `page` ends inside a run that
    /// this window does not continue (this window starts on a turn boundary),
    /// that run never recorded its end, so its pending and running tools
    /// settle as abandoned instead of spinning forever above the newer turns.
    pub fn prepend(&mut self, page: &EntryPage) {
        self.before = page.before;
        if page.entries.is_empty() {
            self.bump_committed_full_rev();
            return;
        }
        let resolved = self.resolve_page(page);
        let prefix = self.build_prepend_prefix(resolved.as_ref().unwrap_or(page));

        if self.items.is_empty() {
            self.replace_with_prefix(prefix);
            return;
        }
        let prefix_run = (prefix.acp_turn.is_some() && !prefix.ended_run)
            .then(|| prefix.run_start.min(prefix.acp_start));
        let shift = self.merge_prefix(prefix);
        if let Some(run_start) = prefix_run {
            self.abandon_prefix_run(run_start, shift);
        }
        self.bump_committed_full_rev();
    }

    /// Replaces page entries with newer revisions received before their page.
    fn resolve_page(&mut self, page: &EntryPage) -> Option<EntryPage> {
        if self.older_upserts.is_empty() {
            return None;
        }
        let mut resolved = page.clone();
        for entry in &mut resolved.entries {
            if let Some(replacement) = self.older_upserts.remove(&entry.id)
                && replacement.rev > entry.rev
            {
                *entry = replacement;
            }
        }
        Some(resolved)
    }

    /// Installs an older prefix when no committed items were loaded yet.
    fn replace_with_prefix(&mut self, mut prefix: Self) {
        prefix.acp_partial = std::mem::take(&mut self.acp_partial);
        prefix.live_meta = std::mem::take(&mut self.live_meta);
        prefix.live_turn = self.live_turn.take();
        prefix.live_tool_overlays = std::mem::take(&mut self.live_tool_overlays);
        prefix.reapply_live_tool_overlays();
        prefix.committed_full_rev = self.committed_full_rev;
        prefix.committed_append_rev = self.committed_append_rev;
        prefix.live_rev = self.live_rev;
        prefix.reconcile_live_after_commit();
        prefix.bump_committed_full_rev();
        prefix.older_upserts = std::mem::take(&mut self.older_upserts);
        prefix.last_seq = match (prefix.last_seq, self.last_seq) {
            (Some(current), Some(older)) => Some(current.max(older)),
            (current, older) => current.or(older),
        };
        *self = prefix;
    }

    /// Merges an older prefix in front of the loaded items and shifts every
    /// index that points into the combined item list.
    fn merge_prefix(&mut self, prefix: Self) -> usize {
        let shift = prefix.items.len();
        self.next_item_rev = self.next_item_rev.max(prefix.next_item_rev);
        self.run_start = self.run_start.saturating_add(shift);
        self.acp_start = self.acp_start.saturating_add(shift);
        if let Some((_, plan_idx)) = &mut self.plan {
            *plan_idx = plan_idx.saturating_add(shift);
        }
        for idx in self.entry_indices.values_mut() {
            *idx = idx.saturating_add(shift);
        }
        self.seen_entries.extend(prefix.seen_entries);
        self.revisions.extend(prefix.revisions);
        self.last_seq = match (self.last_seq, prefix.last_seq) {
            (Some(current), Some(older)) => Some(current.max(older)),
            (current, older) => current.or(older),
        };
        self.entry_indices.extend(prefix.entry_indices);
        self.text_segments.extend(prefix.text_segments);
        self.message_rows.extend(prefix.message_rows);
        self.reactions.extend(prefix.reactions);
        self.leading_raw = prefix.leading_raw;
        self.leading_item_count = prefix.leading_item_count;
        self.leading_prefix = if self.leading_prefix == LeadingPrefix::TurnSeen
            || prefix.leading_prefix == LeadingPrefix::TurnSeen
        {
            LeadingPrefix::TurnSeen
        } else {
            prefix.leading_prefix
        };

        let mut combined = prefix.items;
        combined.append(&mut self.items);
        self.items = combined;
        let mut combined_revs = prefix.item_revs;
        combined_revs.append(&mut self.item_revs);
        self.item_revs = combined_revs;
        shift
    }

    /// Settles tools left pending by a run that ended before the loaded window.
    fn abandon_prefix_run(&mut self, run_start: usize, shift: usize) {
        let end = shift.min(self.items.len());
        for idx in run_start.min(end)..end {
            let TimelineItem::Tool(tool) = &mut self.items[idx] else {
                continue;
            };
            if matches!(tool.status, ToolBadge::Pending | ToolBadge::Running) {
                tool.status = ToolBadge::Abandoned;
                self.touch_item(idx);
            }
        }
    }

    fn build_prepend_prefix(&mut self, page: &EntryPage) -> Self {
        if self.leading_raw.is_empty() {
            let unseen: Vec<&Entry> = page
                .entries
                .iter()
                .filter(|entry| !self.seen_entries.contains(&entry.id))
                .collect();
            return Self::from_entries_with_rev(unseen, page.before, self.next_item_rev);
        }
        let removed_items = self.leading_item_count.min(self.items.len());
        for item in self.items.drain(..removed_items) {
            self.reactions.remove(item.key());
            self.text_segments.remove(item.key());
        }
        self.item_revs.drain(..removed_items);
        self.run_start = self.run_start.saturating_sub(removed_items);
        self.acp_start = self.acp_start.saturating_sub(removed_items);
        if let Some((_, plan_idx)) = &mut self.plan {
            if *plan_idx < removed_items {
                self.plan = None;
            } else {
                *plan_idx -= removed_items;
            }
        }
        for raw in &self.leading_raw {
            self.seen_entries.remove(&raw.id);
            self.message_rows.remove(&raw.id);
            self.entry_indices.remove(&raw.id);
        }
        self.entry_indices.retain(|_, idx| {
            if *idx < removed_items {
                false
            } else {
                *idx -= removed_items;
                true
            }
        });
        let unseen_page = page
            .entries
            .iter()
            .filter(|entry| !self.seen_entries.contains(&entry.id));
        Self::from_entries_with_rev(
            unseen_page.chain(self.leading_raw.iter()),
            page.before,
            self.next_item_rev,
        )
    }

    fn from_entries_with_rev<'a>(
        entries: impl IntoIterator<Item = &'a Entry>,
        before: Option<EntryId>,
        next_item_rev: u64,
    ) -> Self {
        let mut transcript = Self {
            committed_full_rev: 1,
            next_item_rev,
            before,
            ..Self::default()
        };
        transcript.append(entries);
        transcript
    }

    /// Applies hydration only while the projected row matches the downloaded
    /// revision.
    pub fn apply_hydration(&mut self, id: EntryId, rev: u64, data: EntryData) -> bool {
        self.entry_revision(id) == Some(rev) && self.apply_loaded_entry(id, data)
    }

    /// Hydrates a trimmed stored entry in place after `ReadEntry` resolves its
    /// complete payload over the content plane.
    ///
    /// Only an item that still names `id` as its partial entry is replaced.
    /// [`Self::entry_indices`] maps every entry merged into an item (each
    /// plan revision), so a slow reply for a superseded revision cannot
    /// overwrite the newer state with an older payload.
    /// Returns `true` when an item was updated.
    pub fn apply_loaded_entry(&mut self, id: EntryId, data: EntryData) -> bool {
        if let Some(raw) = self.leading_raw.iter_mut().find(|raw| raw.id == id) {
            raw.data = data.clone();
            raw.full = None;
        }
        let Some(&index) = self.entry_indices.get(&id) else {
            return false;
        };
        let changed = {
            let Some(item) = self
                .items
                .get_mut(index)
                .filter(|item| item.partial_entry().is_some_and(|(entry, _)| entry == id))
            else {
                return false;
            };
            hydrate_item(item, id, data)
        };
        if changed {
            self.touch_item(index);
        }
        let refreshed = self.sync_tool_overlay_after_commit(id, index);
        if changed || refreshed {
            self.bump_committed_full_rev();
        }
        changed || refreshed
    }

    /// Folds one committed entry into [`Self::items`], returning `true` if an
    /// earlier committed item was mutated in place (plan/compaction merge)
    /// rather than purely appended.
    fn fold_entry(&mut self, entry: &Entry) -> bool {
        let is_turn_start = entry.data.starts_turn();
        let record_leading = self.record_leading(entry, is_turn_start);

        let Entry { id, full, data, .. } = entry;
        let mutated_existing = match data {
            EntryData::Prompt { prompt, cause } => {
                self.fold_prompt(*id, *full, prompt, cause.clone());
                false
            }
            EntryData::Continued | EntryData::Resumed => {
                self.fold_continued(*id, matches!(data, EntryData::Resumed));
                false
            }
            EntryData::TaskResult {
                thread,
                text,
                outcome,
            } => {
                self.fold_task_result(entry, *thread, text, outcome.clone());
                false
            }
            EntryData::Transcript(entry) => self.transcript_entry(*id, *full, entry),
            EntryData::Run(end) => self.finish_run(*id, end),
            EntryData::Reply { quote, text, .. } => {
                self.fold_reply(*id, quote, text);
                false
            }
        };

        if record_leading && !is_turn_start {
            self.leading_item_count = self.items.len();
        }
        mutated_existing
    }

    /// Tracks leading incomplete-turn raw entries that are re-folded when an
    /// older page arrives.
    fn record_leading(&mut self, entry: &Entry, is_turn_start: bool) -> bool {
        match self.leading_prefix {
            LeadingPrefix::Empty | LeadingPrefix::MidTurn if is_turn_start => {
                self.leading_prefix = LeadingPrefix::TurnSeen;
                false
            }
            LeadingPrefix::Empty | LeadingPrefix::MidTurn => {
                self.leading_prefix = LeadingPrefix::MidTurn;
                self.leading_raw.push(entry.clone());
                true
            }
            LeadingPrefix::TurnSeen => false,
        }
    }

    fn fold_prompt(
        &mut self,
        id: EntryId,
        full: Option<u64>,
        prompt: &Prompt,
        cause: viz_protocol::PromptCause,
    ) {
        let steered = self.acp_turn.is_some() && !self.ended_run;
        if !prompt.text.trim().is_empty() || !prompt.refs.is_empty() {
            self.message_rows.insert(id, format!("e{id}-0-row"));
            let index = self.push_item(TimelineItem::User(User {
                key: format!("e{id}-0"),
                provenance: EntryProvenance::stored(id, full),
                prompt: prompt.clone(),
                cause,
                steered,
            }));
            self.entry_indices.insert(id, index);
        }
        self.start(id, steered);
    }

    fn fold_continued(&mut self, id: EntryId, resumed: bool) {
        self.push_item(TimelineItem::Continued {
            key: format!("e{id}"),
            resumed,
        });
        self.start(id, false);
    }

    fn fold_task_result(
        &mut self,
        entry: &Entry,
        thread: ThreadId,
        text: &str,
        outcome: Option<TaskOutcome>,
    ) {
        let id = entry.id;
        self.message_rows.insert(id, format!("e{id}"));
        let index = self.push_item(TimelineItem::TaskResult(TaskResultRow::from_wire(
            id, entry.full, thread, text, outcome,
        )));
        self.entry_indices.insert(id, index);
        self.start(id, false);
    }

    /// A bot's reply: its own message, never merged with the prose around
    /// it.
    fn fold_reply(&mut self, id: EntryId, quote: &str, text: &str) {
        let key = format!("e{id}");
        self.message_rows.insert(id, key.clone());
        let index = self.push_item(TimelineItem::Text {
            message: key.clone(),
            key,
            text: present::reply(quote, text),
            started_at: None,
            ended_at: None,
        });
        self.entry_indices.insert(id, index);
    }

    fn transcript_entry(
        &mut self,
        id: EntryId,
        full: Option<u64>,
        entry: &TranscriptEntry,
    ) -> bool {
        match &entry.body {
            Body::Text(segment) => {
                let index = self.commit_text(id, &entry.key, segment, TextKind::Text);
                let key = self.items[index].key().to_owned();
                self.entry_indices.insert(id, index);
                self.message_rows.insert(id, key);
                false
            }
            Body::Thought(segment) => {
                let index = self.commit_text(id, &entry.key, segment, TextKind::Thought);
                let key = self.items[index].key().to_owned();
                self.entry_indices.insert(id, index);
                self.message_rows.insert(id, key);
                false
            }
            Body::Tool(record) => {
                self.push_committed_tool(id, full, record);
                false
            }
            Body::Plan(plan) => self.fold_committed_plan(id, full, plan),
            Body::Compaction(compaction) => self.fold_committed_compaction(id, full, compaction),
            Body::Media(media) => {
                self.push_item(TimelineItem::Media(MediaRow::from_wire(
                    format!("e{id}"),
                    EntryProvenance::stored(id, full),
                    media,
                )));
                false
            }
            Body::SessionMessage(message) => self.fold_committed_session_message(id, full, message),
        }
    }

    fn push_committed_tool(&mut self, id: EntryId, full: Option<u64>, record: &ToolCall) {
        let tool = project_tool(
            self.acp_turn.as_deref(),
            record,
            EntryProvenance::stored(id, full),
        );
        self.committed_turn_tools.insert(record.id.clone(), id);
        self.message_rows.insert(id, tool.key.clone());
        let index = self.push_item(TimelineItem::Tool(Box::new(tool)));
        self.entry_indices.insert(id, index);
    }

    fn fold_committed_plan(&mut self, id: EntryId, full: Option<u64>, plan: &Plan) -> bool {
        if matches!(plan.content, PlanContent::Removed) {
            return self.remove_committed_plan(plan.id.as_deref());
        }
        let projected =
            PlanRow::from_wire(format!("e{id}"), EntryProvenance::stored(id, full), plan);
        let existing_index = self
            .plan
            .as_ref()
            .filter(|(prev_id, _)| *prev_id == plan.id)
            .map(|(_, index)| *index)
            .or_else(|| {
                plan.id.as_deref().and_then(|target| {
                    self.items.iter().rposition(|item| {
                        matches!(
                            item,
                            TimelineItem::Plan(existing)
                                if existing.id.as_deref() == Some(target)
                        )
                    })
                })
            });
        if let Some(index) = existing_index
            && let Some(TimelineItem::Plan(existing)) = self.items.get_mut(index)
        {
            existing.provenance = projected.provenance;
            existing.data.at = projected.at.or(existing.at);
            existing.data.content = projected.data.content;
            self.plan = Some((plan.id.clone(), index));
            self.entry_indices.insert(id, index);
            self.touch_item(index);
            true
        } else {
            let index = self.push_item(TimelineItem::Plan(projected));
            self.plan = Some((plan.id.clone(), index));
            self.entry_indices.insert(id, index);
            false
        }
    }

    fn remove_committed_plan(&mut self, plan_id: Option<&str>) -> bool {
        let Some(target) = plan_id else {
            return false;
        };
        let Some(index) = self.items.iter().rposition(|item| {
            matches!(
                item,
                TimelineItem::Plan(existing) if existing.id.as_deref() == Some(target)
            )
        }) else {
            return false;
        };
        self.items.remove(index);
        self.item_revs.remove(index);
        if self.run_start > index {
            self.run_start -= 1;
        }
        if self.acp_start > index {
            self.acp_start -= 1;
        }
        if self.leading_item_count > index {
            self.leading_item_count -= 1;
        }
        self.entry_indices.retain(|_, idx| {
            if *idx == index {
                false
            } else {
                if *idx > index {
                    *idx -= 1;
                }
                true
            }
        });
        match &mut self.plan {
            Some((_, plan_idx)) if *plan_idx == index => self.plan = None,
            Some((_, plan_idx)) if *plan_idx > index => *plan_idx -= 1,
            _ => {}
        }
        true
    }

    fn fold_committed_compaction(
        &mut self,
        id: EntryId,
        full: Option<u64>,
        compaction: &Compaction,
    ) -> bool {
        let projected = CompactionRow::from_wire(
            format!("e{id}"),
            EntryProvenance::stored(id, full),
            compaction,
        );
        if let Some(offset) = self.items[self.acp_start..].iter().position(
            |item| matches!(item, TimelineItem::Compaction(prev) if prev.id == compaction.id),
        ) {
            let index = self.acp_start + offset;
            if let TimelineItem::Compaction(existing) = &mut self.items[index] {
                let key = existing.key.clone();
                existing.absorb_compaction(CompactionRow::from_wire(
                    key,
                    projected.provenance,
                    compaction,
                ));
                self.message_rows.insert(id, existing.key.clone());
                self.entry_indices.insert(id, index);
                self.touch_item(index);
            }
            true
        } else {
            let key = projected.key.clone();
            let index = self.push_item(TimelineItem::Compaction(projected));
            self.message_rows.insert(id, key);
            self.entry_indices.insert(id, index);
            false
        }
    }

    fn update_compaction(&mut self, id: EntryId, full: Option<u64>, compaction: &Compaction) {
        let Some(&index) = self.entry_indices.get(&id) else {
            return;
        };
        let Some(TimelineItem::Compaction(existing)) = self.items.get_mut(index) else {
            return;
        };
        let key = existing.key.clone();
        existing.absorb_compaction(CompactionRow::from_wire(
            key,
            EntryProvenance::stored(id, full),
            compaction,
        ));
        self.touch_item(index);
    }

    fn fold_committed_session_message(
        &mut self,
        id: EntryId,
        full: Option<u64>,
        message: &SessionMessageRecord,
    ) -> bool {
        let projected = SessionMessageRow::from_wire(
            format!("e{id}"),
            EntryProvenance::stored(id, full),
            message,
        );
        if let Some(offset) = self.items[self.acp_start..].iter().position(
            |item| matches!(item, TimelineItem::SessionMessage(prev) if prev.id == message.id),
        ) {
            let index = self.acp_start + offset;
            if let TimelineItem::SessionMessage(existing) = &mut self.items[index] {
                existing.provenance = projected.provenance;
                existing.data.sender_session_id = projected
                    .data
                    .sender_session_id
                    .or_else(|| existing.data.sender_session_id.clone());
                existing.data.recipient_session_id = projected
                    .data
                    .recipient_session_id
                    .or_else(|| existing.data.recipient_session_id.clone());
                existing.data.text = projected.data.text;
                self.message_rows.insert(id, existing.key.clone());
                self.entry_indices.insert(id, index);
                self.touch_item(index);
            }
            true
        } else {
            let key = projected.key.clone();
            let index = self.push_item(TimelineItem::SessionMessage(projected));
            self.message_rows.insert(id, key);
            self.entry_indices.insert(id, index);
            false
        }
    }

    fn finish_run(&mut self, id: EntryId, end: &RunEnd) -> bool {
        let mut mutated = self.clear_live_tool_overlays();
        let RunAggregate {
            prose_parts,
            last_prose,
            started_at,
            ended_at,
            abandoned,
        } = self.aggregate_run();
        if !abandoned.is_empty() {
            mutated = true;
        }
        for idx in abandoned {
            self.touch_item(idx);
        }
        self.acp_turn = None;
        self.ended_run = true;
        self.committed_turn_tools.clear();
        self.plan = None;
        // Discord replies name the run end. Show their reactions on its last
        // answer row.
        if let Some(index) = last_prose {
            self.entry_indices.insert(id, index);
        }
        self.push_run_outcome(id, end);
        let answer = if prose_parts.is_empty() {
            end.answer.clone().unwrap_or_default()
        } else {
            prose_parts.join("\n\n")
        };
        if !answer.is_empty() || end.usage.is_some() || end.stop_reason.is_some() {
            self.push_item(TimelineItem::TurnEnd(RunSummaryRow {
                key: format!("e{id}-end"),
                answer,
                end: end.clone(),
                started_at,
                ended_at,
            }));
        }
        mutated
    }

    /// Settles abandoned tools and gathers prose and timestamps for the run's
    /// final segment.
    fn aggregate_run(&mut self) -> RunAggregate {
        let run_start = self.run_start.min(self.acp_start).min(self.items.len());
        let acp_start = self.acp_start.min(self.items.len());
        let mut aggregate = RunAggregate::default();
        for (offset, item) in self.items[run_start..].iter_mut().enumerate() {
            let idx = run_start + offset;
            let in_final_segment = idx >= acp_start;
            match item {
                TimelineItem::Tool(tool) => {
                    aggregate_tool(&mut aggregate, tool, idx, in_final_segment);
                }
                TimelineItem::Text {
                    text,
                    started_at: text_started,
                    ended_at: text_ended,
                    ..
                } if in_final_segment => {
                    aggregate.started_at = min_opt(aggregate.started_at, *text_started);
                    aggregate.ended_at =
                        max_opt(aggregate.ended_at, (*text_ended).or(*text_started));
                    if !text.trim().is_empty() {
                        aggregate.last_prose = Some(idx);
                        aggregate.prose_parts.push(text.clone());
                    }
                }
                TimelineItem::Thinking {
                    started_at: thought_started,
                    ended_at: thought_ended,
                    ..
                } if in_final_segment => {
                    aggregate.started_at = min_opt(aggregate.started_at, *thought_started);
                    aggregate.ended_at =
                        max_opt(aggregate.ended_at, (*thought_ended).or(*thought_started));
                }
                TimelineItem::Compaction(compaction) if in_final_segment => {
                    aggregate.started_at = min_opt(
                        aggregate.started_at,
                        (compaction.started_at > 0).then_some(compaction.started_at),
                    );
                    aggregate.ended_at = max_opt(
                        aggregate.ended_at,
                        (compaction.ended_at > 0).then_some(compaction.ended_at),
                    );
                }
                TimelineItem::User(_)
                | TimelineItem::Text { .. }
                | TimelineItem::Thinking { .. }
                | TimelineItem::Plan(_)
                | TimelineItem::Compaction(_)
                | TimelineItem::Media(_)
                | TimelineItem::SessionMessage(_)
                | TimelineItem::Continued { .. }
                | TimelineItem::TurnStatus { .. }
                | TimelineItem::TaskResult(_)
                | TimelineItem::Notice { .. }
                | TimelineItem::TurnEnd(_) => {}
            }
        }
        aggregate
    }

    /// Pushes the notice or stop-reason row that describes how the run ended.
    fn push_run_outcome(&mut self, id: EntryId, end: &RunEnd) {
        if let Some(text) = &end.error {
            self.push_item(TimelineItem::Notice {
                key: format!("e{id}"),
                failure: end.failure.clone(),
                text: text.clone(),
            });
            return;
        }
        let Some(reason) = end
            .stop_reason
            .as_ref()
            .filter(|reason| !matches!(reason, StopReason::EndTurn | StopReason::Steered))
        else {
            return;
        };
        let text = present::format_stop_reason(reason).map_or_else(
            || format!("Run ended: {}", reason.as_str().replace('_', " ")),
            str::to_owned,
        );
        self.push_item(TimelineItem::TurnStatus {
            key: format!("e{id}"),
            stop_reason: reason.clone(),
            text,
        });
    }

    fn update_tool(&mut self, id: EntryId, record: &ToolCall, full: Option<u64>) {
        let Some(&index) = self.entry_indices.get(&id) else {
            return;
        };
        if let Some(TimelineItem::Tool(tool)) = self.items.get_mut(index) {
            let mut updated = project_tool(None, record, EntryProvenance::stored(id, full));
            if tool.status == ToolBadge::Abandoned
                && matches!(updated.status, ToolBadge::Pending | ToolBadge::Running)
            {
                updated.status = ToolBadge::Abandoned;
            }
            updated.key.clone_from(&tool.key);
            **tool = updated;
        }
        self.sync_tool_overlay_after_commit(id, index);
        self.touch_item(index);
    }

    fn update_text(&mut self, id: EntryId, key: &str, segment: &Segment, kind: TextKind) {
        let Some(&index) = self.entry_indices.get(&id) else {
            return;
        };
        let Some(item_key) = self.items.get(index).map(|item| item.key().to_owned()) else {
            return;
        };
        let (first, single, range) = {
            let Some(segments) = self.text_segments.get_mut(&item_key) else {
                return;
            };
            let Some(position) = segments.iter().position(|part| part.entry == id) else {
                return;
            };
            let range = segments[position].range.clone();
            let old_len = range.end - range.start;
            let new_len = segment.text.len();
            segments[position].range = range.start..range.start + new_len;
            if new_len >= old_len {
                let delta = new_len - old_len;
                for part in &mut segments[position + 1..] {
                    part.range.start += delta;
                    part.range.end += delta;
                }
            } else {
                let delta = old_len - new_len;
                for part in &mut segments[position + 1..] {
                    part.range.start -= delta;
                    part.range.end -= delta;
                }
            }
            (position == 0, segments.len() == 1, range)
        };
        let Some(parts) = self
            .items
            .get_mut(index)
            .and_then(|item| item.text_parts_mut(kind))
        else {
            return;
        };
        parts.text.replace_range(range, &segment.text);
        if first {
            key.clone_into(parts.key);
            if !segment.message.is_empty() {
                segment.message.clone_into(parts.message);
            }
            *parts.started_at = segment.started_at;
            if single {
                *parts.ended_at = segment.ended_at;
            } else {
                *parts.ended_at = max_opt(*parts.ended_at, segment.ended_at);
            }
        } else {
            if parts.message.is_empty() && !segment.message.is_empty() {
                segment.message.clone_into(parts.message);
            }
            *parts.ended_at = max_opt(*parts.ended_at, segment.ended_at);
        }
        self.touch_item(index);
    }

    fn start(&mut self, id: EntryId, steered: bool) {
        self.clear_live_tool_overlays();
        self.acp_turn = Some(id.to_string());
        if !steered || self.ended_run {
            self.run_start = self.items.len();
        }
        self.ended_run = false;
        self.acp_start = self.items.len();
        self.acp_text_index = None;
        self.committed_turn_tools.clear();
        self.plan = None;
    }

    fn commit_text(&mut self, id: EntryId, key: &str, segment: &Segment, kind: TextKind) -> usize {
        self.acp_text_index = text_index(key);
        if self.items.len() > self.acp_start {
            let last_idx = self.items.len() - 1;
            let item_key = self.items[last_idx].key().to_owned();
            let start = self.items[last_idx]
                .text_parts_mut(kind)
                .filter(|parts| same_message(parts.message, &segment.message))
                .map(|parts| {
                    if parts.message.is_empty() && !segment.message.is_empty() {
                        parts.message.clone_from(&segment.message);
                    }
                    let start = parts.text.len();
                    parts.text.push_str(&segment.text);
                    *parts.started_at = min_opt(*parts.started_at, segment.started_at);
                    *parts.ended_at = max_opt(*parts.ended_at, segment.ended_at);
                    start
                });
            if let Some(start) = start {
                self.text_segments
                    .entry(item_key)
                    .or_default()
                    .push(TextSegment {
                        entry: id,
                        range: start..start + segment.text.len(),
                    });
                self.touch_item(last_idx);
                return last_idx;
            }
        }
        let index = self.push_item(TimelineItem::from_segment(
            key.to_owned(),
            segment.clone(),
            kind,
        ));
        self.text_segments.insert(
            key.to_owned(),
            vec![TextSegment {
                entry: id,
                range: 0..segment.text.len(),
            }],
        );
        index
    }
}

impl ToolProgress {
    fn of(record: &ToolCall) -> Self {
        Self {
            terminals: record.terminals.clone(),
            exit: record.exit.clone(),
            display_output: record.display_output.clone(),
        }
    }

    fn apply_to(&self, record: &mut ToolCall) {
        record.terminals.clone_from(&self.terminals);
        record.exit.clone_from(&self.exit);
        record.display_output.clone_from(&self.display_output);
    }

    fn merged_with(&self, live: &Self) -> Self {
        let mut terminals = self.terminals.clone();
        for terminal in &live.terminals {
            if let Some(existing) = terminals.iter_mut().find(|known| known.id == terminal.id) {
                existing.clone_from(terminal);
            } else {
                terminals.push(terminal.clone());
            }
        }
        Self {
            terminals,
            exit: live.exit.clone().or_else(|| self.exit.clone()),
            display_output: live.display_output.clone(),
        }
    }
}

/// Applies a complete stored payload to the matching projected item, returning
/// whether an item changed.
fn hydrate_item(item: &mut TimelineItem, id: EntryId, data: EntryData) -> bool {
    match data {
        EntryData::Transcript(entry) => hydrate_transcript_item(item, id, &entry),
        EntryData::Prompt { prompt, cause } => {
            let TimelineItem::User(user) = item else {
                return false;
            };
            user.prompt = prompt;
            user.cause = cause;
            user.provenance = EntryProvenance::stored(id, None);
            true
        }
        EntryData::TaskResult {
            thread,
            text,
            outcome,
        } => {
            let TimelineItem::TaskResult(existing) = item else {
                return false;
            };
            let key = existing.key.clone();
            *existing = TaskResultRow {
                key,
                provenance: EntryProvenance::stored(id, None),
                thread,
                outcome,
                detail: text.trim().to_owned(),
            };
            true
        }
        EntryData::Run(_) | EntryData::Continued | EntryData::Resumed | EntryData::Reply { .. } => {
            false
        }
    }
}

fn hydrate_transcript_item(item: &mut TimelineItem, id: EntryId, entry: &TranscriptEntry) -> bool {
    match &entry.body {
        Body::Tool(record) => hydrate_tool(item, id, record),
        Body::Plan(plan) => {
            if matches!(plan.content, PlanContent::Removed) {
                return false;
            }
            let TimelineItem::Plan(existing) = item else {
                return false;
            };
            let key = existing.key.clone();
            *existing = PlanRow::from_wire(key, EntryProvenance::stored(id, None), plan);
            true
        }
        Body::Compaction(compaction) => {
            let TimelineItem::Compaction(existing) = item else {
                return false;
            };
            let key = existing.key.clone();
            *existing =
                CompactionRow::from_wire(key, EntryProvenance::stored(id, None), compaction);
            true
        }
        Body::SessionMessage(message) => {
            let TimelineItem::SessionMessage(existing) = item else {
                return false;
            };
            let key = existing.key.clone();
            *existing =
                SessionMessageRow::from_wire(key, EntryProvenance::stored(id, None), message);
            true
        }
        Body::Text(_) | Body::Thought(_) | Body::Media(_) => false,
    }
}

fn hydrate_tool(item: &mut TimelineItem, id: EntryId, record: &ToolCall) -> bool {
    let TimelineItem::Tool(tool) = item else {
        return false;
    };
    let was_abandoned = tool.status == ToolBadge::Abandoned;
    let mut parsed = project_tool(None, record, EntryProvenance::stored(id, None));
    if was_abandoned && matches!(parsed.status, ToolBadge::Pending | ToolBadge::Running) {
        parsed.status = ToolBadge::Abandoned;
    }
    parsed.key.clone_from(&tool.key);
    **tool = parsed;
    true
}

fn same_message(first: &str, second: &str) -> bool {
    first == second || first.is_empty() || second.is_empty()
}

fn strip_committed_prefix(item: &mut TimelineItem, meta: &mut LiveEntryMeta) {
    if meta.committed_prefix_len == 0 {
        return;
    }
    if let TimelineItem::Text { key, text, .. } | TimelineItem::Thinking { key, text, .. } = item {
        let drain = meta.committed_prefix_len.min(text.len());
        text.drain(..drain);
        key.clone_from(&meta.wire_key);
    }
    meta.committed_prefix_len = 0;
}

fn apply_live_text(
    item: &mut TimelineItem,
    wire_key: &str,
    segment: &Segment,
    prefix_len: usize,
    kind: TextKind,
) -> bool {
    let Some(parts) = item.text_parts_mut(kind) else {
        return false;
    };
    wire_key.clone_into(parts.key);
    segment.message.clone_into(parts.message);
    *parts.started_at = segment.started_at;
    *parts.ended_at = segment.ended_at;
    parts.text.truncate(prefix_len.min(parts.text.len()));
    parts.text.push_str(&segment.text);
    true
}

fn aggregate_tool(
    aggregate: &mut RunAggregate,
    tool: &mut ToolRow,
    idx: usize,
    in_final_segment: bool,
) {
    if matches!(tool.status, ToolBadge::Pending | ToolBadge::Running) {
        tool.status = ToolBadge::Abandoned;
        aggregate.abandoned.push(idx);
    }
    if in_final_segment {
        aggregate.started_at = min_opt(aggregate.started_at, tool.record.started_at);
        aggregate.ended_at = max_opt(
            aggregate.ended_at,
            tool.record.ended_at.or(tool.record.started_at),
        );
    }
}

#[derive(Debug, Default)]
struct RunAggregate {
    prose_parts: Vec<String>,
    last_prose: Option<usize>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    abandoned: Vec<usize>,
}

/// Committed text segment that a live streamed segment continues.
struct CommittedText<'a> {
    key: &'a str,
    text: &'a str,
    started_at: Option<i64>,
}

fn preceding_committed_text<'a>(
    items: &'a [TimelineItem],
    acp_start: usize,
    kind: TextKind,
    live_message: &str,
) -> Option<CommittedText<'a>> {
    let settled = items.last().filter(|_| items.len() > acp_start)?;
    match (kind, settled) {
        (
            TextKind::Text,
            TimelineItem::Text {
                key,
                message,
                text,
                started_at,
                ..
            },
        )
        | (
            TextKind::Thought,
            TimelineItem::Thinking {
                key,
                message,
                text,
                started_at,
                ..
            },
        ) if same_message(message, live_message) => Some(CommittedText {
            key: key.as_str(),
            text: text.as_str(),
            started_at: *started_at,
        }),
        _ => None,
    }
}

fn min_opt(first: Option<i64>, second: Option<i64>) -> Option<i64> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (first, second) => first.or(second),
    }
}

fn max_opt(first: Option<i64>, second: Option<i64>) -> Option<i64> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.max(second)),
        (first, second) => first.or(second),
    }
}

fn is_plan_with_id(item: &TimelineItem, target: &str) -> bool {
    matches!(item, TimelineItem::Plan(existing) if existing.id.as_deref() == Some(target))
}

fn text_index(key: &str) -> Option<usize> {
    key.rsplit_once(':')?.1.parse().ok()
}
