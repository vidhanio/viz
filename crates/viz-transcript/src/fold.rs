//! Pure folding of committed server entries, live ACP turn deltas, anchored
//! pagination splices, and lazily hydrated entries into [`Transcript`].

use std::collections::{HashMap, HashSet};

use viz_protocol::{
    Body, Entry, EntryData, EntryId, EntryPage, LiveDelta, LiveTurn, RunEnd, Segment, StopReason,
    ToolCall, TranscriptEntry,
};

use super::{
    CompactionRow, LeadingPrefix, LiveEntryMeta, MediaRow, OrphanUpdate, PlanRow, RunSummaryRow,
    TaskResultRow, TimelineItem, ToolBadge, Transcript, User, tool::project_tool,
};
use crate::present;

impl Transcript {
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
            if !self.acp_partial.is_empty() || self.live_turn.is_some() {
                self.acp_partial.clear();
                self.live_meta.clear();
                self.live_turn = None;
                self.bump_live_rev();
            }
            return;
        };

        if self.live_turn.as_deref() != Some(turn.as_str()) {
            self.acp_partial.clear();
            self.live_meta.clear();
            self.live_turn = Some(turn.clone());
        }

        if !delta.remove.is_empty() {
            let removing: HashSet<&str> = delta.remove.iter().map(String::as_str).collect();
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
            self.upsert_live_entry(&turn, entry);
        }

        self.sort_live_entries();
        self.refresh_leading_live_text_prefix();
        self.bump_live_rev();
    }

    /// Replaces the live uncommitted ACP tail from a full [`LiveTurn`]
    /// snapshot (used on initial watch snapshot and scene fixtures).
    pub fn sync_acp(&mut self, live: Option<&LiveTurn>) {
        self.acp_partial.clear();
        self.live_meta.clear();
        let Some(live) = live.filter(|live| {
            !self.ended_run && self.acp_turn.as_ref().is_none_or(|turn| turn == &live.turn)
        }) else {
            self.live_turn = None;
            self.bump_live_rev();
            return;
        };
        self.live_turn = Some(live.turn.clone());
        for entry in &live.entries {
            self.upsert_live_entry(&live.turn, entry);
        }
        self.sort_live_entries();
        self.refresh_leading_live_text_prefix();
        self.bump_live_rev();
    }

    /// Prunes live entries that were superseded by newly committed entries in
    /// [`Self::items`] and updates any merged committed-text prefix.
    fn reconcile_live_after_commit(&mut self) {
        if self.acp_partial.is_empty() {
            return;
        }
        if self.ended_run
            || self
                .acp_turn
                .as_ref()
                .zip(self.live_turn.as_ref())
                .is_some_and(|(active, live)| active != live)
        {
            self.acp_partial.clear();
            self.live_meta.clear();
            self.live_turn = None;
            self.bump_live_rev();
            return;
        }
        let committed_text = self.acp_text_index;
        let committed_tools = &self.committed_turn_tools;
        let mut keep = 0usize;
        for i in 0..self.acp_partial.len() {
            let remove = match &self.acp_partial[i] {
                TimelineItem::Text { .. } | TimelineItem::Thinking { .. } => committed_text
                    .is_some_and(|c| {
                        text_index(&self.live_meta[i].wire_key).is_none_or(|idx| idx <= c)
                    }),
                TimelineItem::Tool(tool) => committed_tools.contains(&tool.record.id),
                _ => false,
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
        self.refresh_leading_live_text_prefix();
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
        let (thinking, live_message) = match first_item {
            TimelineItem::Text { message, .. } => (false, message.as_str()),
            TimelineItem::Thinking { message, .. } => (true, message.as_str()),
            _ => return,
        };
        let Some((committed_key, committed_text, committed_started)) =
            preceding_committed_text(&self.items, self.acp_start, thinking, live_message)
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
        if key == committed_key && first_meta.committed_prefix_len == committed_text.len() {
            return;
        }
        let live_tail = text[first_meta.committed_prefix_len.min(text.len())..].to_owned();
        text.clear();
        text.push_str(committed_text);
        first_meta.committed_prefix_len = committed_text.len();
        text.push_str(&live_tail);
        committed_key.clone_into(key);
        *started_at = committed_started.or(*started_at);
    }

    /// Upserts a streaming prose or thinking segment. Committed-prefix merging
    /// happens exclusively after sorting in
    /// [`Self::refresh_leading_live_text_prefix`].
    fn upsert_live_text(
        &mut self,
        entry: &TranscriptEntry,
        segment: &Segment,
        thinking: bool,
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
            match &mut self.acp_partial[idx] {
                TimelineItem::Text { text, ended_at, .. }
                | TimelineItem::Thinking { text, ended_at, .. } => {
                    text.truncate(prefix_len.min(text.len()));
                    text.push_str(&segment.text);
                    *ended_at = segment.ended_at;
                    return;
                }
                _ => {
                    self.acp_partial.remove(idx);
                    self.live_meta.remove(idx);
                }
            }
        }
        self.acp_partial.push(TimelineItem::from_segment(
            entry.key.clone(),
            segment.clone(),
            thinking,
        ));
        self.live_meta.push(LiveEntryMeta {
            wire_key: entry.key.clone(),
            order: entry.order,
            committed_prefix_len: 0,
        });
    }

    fn upsert_live_entry(&mut self, turn: &str, entry: &TranscriptEntry) {
        let existing_idx = self
            .live_meta
            .iter()
            .position(|meta| meta.wire_key == entry.key);
        match &entry.body {
            Body::Text(segment) | Body::Thought(segment) => {
                let thinking = matches!(&entry.body, Body::Thought(_));
                self.upsert_live_text(entry, segment, thinking, existing_idx);
            }
            Body::Tool(record) => {
                if self.committed_turn_tools.contains(&record.id) {
                    if let Some(idx) = existing_idx {
                        self.acp_partial.remove(idx);
                        self.live_meta.remove(idx);
                    }
                    return;
                }
                let parsed = TimelineItem::Tool(Box::new(project_tool(Some(turn), record, false)));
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
            Body::Plan(plan) => {
                let item =
                    TimelineItem::Plan(PlanRow::from_wire(entry.key.clone(), None, None, plan));
                self.replace_or_push_live(existing_idx, entry, item);
            }
            Body::Compaction(c) => {
                let item = TimelineItem::Compaction(CompactionRow::from_wire(
                    entry.key.clone(),
                    None,
                    None,
                    c,
                ));
                self.replace_or_push_live(existing_idx, entry, item);
            }
            Body::Media(m) => {
                let item =
                    TimelineItem::Media(MediaRow::from_wire(entry.key.clone(), None, None, m));
                self.replace_or_push_live(existing_idx, entry, item);
            }
        }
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
        let sorted = self.live_meta.windows(2).all(|w| w[0].order <= w[1].order);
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
        let mut any = false;
        let mut mutated_existing = false;
        for entry in entries {
            let pending = self.older_upserts.remove(&entry.id);
            let entry = pending
                .as_ref()
                .filter(|pending| pending.rev > entry.rev)
                .unwrap_or(entry);
            if entry.rev > 0 {
                if self.has_entry(entry.id) {
                    let revision = self.revisions.entry(entry.id).or_default();
                    if *revision >= entry.rev {
                        continue;
                    }
                    *revision = entry.rev;
                    if let EntryData::Transcript(TranscriptEntry {
                        body: Body::Tool(record),
                        ..
                    }) = &entry.data
                    {
                        self.update_tool(entry.id, entry.id, record, entry.full);
                        if let Some(raw) =
                            self.leading_raw.iter_mut().find(|raw| raw.id == entry.id)
                        {
                            *raw = entry.clone();
                        }
                        any = true;
                        mutated_existing = true;
                    }
                    continue;
                }
                if self.last_entry.is_some_and(|last| entry.id < last) {
                    let staged = self
                        .older_upserts
                        .entry(entry.id)
                        .or_insert_with(|| entry.clone());
                    if staged.rev < entry.rev {
                        *staged = entry.clone();
                    }
                    continue;
                }
                self.revisions.insert(entry.id, entry.rev);
            }
            if !self.seen_entries.insert(entry.id) {
                continue;
            }
            self.last_entry = Some(self.last_entry.map_or(entry.id, |last| last.max(entry.id)));
            any = true;
            mutated_existing |= self.fold_entry(entry);
        }
        if any {
            self.reconcile_live_after_commit();
            if mutated_existing {
                self.bump_committed_full_rev();
            } else {
                self.bump_committed_append_rev();
            }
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
    /// are re-folded together with `page`.
    ///
    /// `ToolUpdate`s this window holds for tools on the new page are replayed
    /// onto them. When `page` ends inside a run that this window does not
    /// continue (this window starts on a turn boundary), that run never
    /// recorded its end, so its pending and running tools settle as
    /// abandoned instead of spinning forever above the newer turns.
    pub fn prepend(&mut self, page: &EntryPage) {
        self.before = page.before;
        if page.entries.is_empty() {
            self.bump_committed_full_rev();
            return;
        }
        let newer_orphans = std::mem::take(&mut self.orphan_updates);
        let projected = if self.older_upserts.is_empty() {
            None
        } else {
            let mut resolved = page.clone();
            for entry in &mut resolved.entries {
                if let Some(replacement) = self.older_upserts.remove(&entry.id)
                    && replacement.rev > entry.rev
                {
                    *entry = replacement;
                }
            }
            Some(resolved)
        };
        let mut prefix = self.build_prepend_prefix(projected.as_ref().unwrap_or(page));

        if self.items.is_empty() {
            prefix.acp_partial = std::mem::take(&mut self.acp_partial);
            prefix.live_meta = std::mem::take(&mut self.live_meta);
            prefix.live_turn = self.live_turn.take();
            prefix.committed_full_rev = self.committed_full_rev;
            prefix.committed_append_rev = self.committed_append_rev;
            prefix.live_rev = self.live_rev;
            prefix.reconcile_live_after_commit();
            prefix.bump_committed_full_rev();
            prefix.older_upserts = std::mem::take(&mut self.older_upserts);
            *self = prefix;
            self.adopt_orphans(newer_orphans);
            return;
        }
        let prefix_run = (prefix.acp_turn.is_some() && !prefix.ended_run)
            .then(|| prefix.run_start.min(prefix.acp_start));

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
        self.entry_indices.extend(prefix.entry_indices);
        self.message_rows.extend(prefix.message_rows);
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

        self.orphan_updates = prefix.orphan_updates;
        self.adopt_orphans(newer_orphans);
        if let Some(run_start) = prefix_run {
            let end = shift.min(self.items.len());
            for idx in run_start.min(end)..end {
                if let TimelineItem::Tool(tool) = &mut self.items[idx]
                    && matches!(tool.status, ToolBadge::Pending | ToolBadge::Running)
                {
                    tool.status = ToolBadge::Abandoned;
                    self.touch_item(idx);
                }
            }
        }
        self.bump_committed_full_rev();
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
        self.items.drain(..removed_items);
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

    /// Applies `newer` orphaned `ToolUpdate`s whose targets are now loaded
    /// and keeps the rest, letting `newer` win over older orphans.
    fn adopt_orphans(&mut self, newer: HashMap<EntryId, OrphanUpdate>) {
        for (target, (payload, record, full)) in newer {
            if self.entry_indices.contains_key(&target) {
                self.update_tool(target, payload, &record, full);
            } else {
                self.orphan_updates.insert(target, (payload, record, full));
            }
        }
    }

    /// Applies hydration only while the projected row matches the downloaded
    /// revision.
    pub fn apply_hydration(&mut self, id: EntryId, rev: u64, data: EntryData) -> bool {
        self.entry_revision(id) == Some(rev) && self.apply_loaded_entry(id, data)
    }

    /// Hydrates a trimmed stored entry in place after
    /// `ContentRequest::GetEntry` resolves its complete payload over the
    /// content plane.
    ///
    /// Only an item that still names `id` as its partial entry is replaced.
    /// [`Self::entry_indices`] maps every entry merged into an item (each
    /// plan revision, each `ToolUpdate`), so a slow reply for a superseded
    /// revision cannot overwrite the newer state with an older payload.
    /// Returns `true` when an item was updated.
    pub fn apply_loaded_entry(&mut self, id: EntryId, data: EntryData) -> bool {
        if let Some(raw) = self.leading_raw.iter_mut().find(|raw| raw.id == id) {
            raw.data = data.clone();
            raw.full = None;
        }
        let Some(&index) = self.entry_indices.get(&id) else {
            return false;
        };
        let Some(item) = self
            .items
            .get_mut(index)
            .filter(|item| item.partial_entry().is_some_and(|(entry, _)| entry == id))
        else {
            return false;
        };
        let changed = match (item, data) {
            (
                TimelineItem::Tool(tool),
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Tool(record),
                    ..
                })
                | EntryData::ToolUpdate { record, .. },
            ) => {
                let was_abandoned = tool.status == ToolBadge::Abandoned;
                let mut parsed = project_tool(None, &record, true);
                if was_abandoned && matches!(parsed.status, ToolBadge::Pending | ToolBadge::Running)
                {
                    parsed.status = ToolBadge::Abandoned;
                }
                parsed.key.clone_from(&tool.key);
                parsed.entry = Some(id);
                parsed.full = None;
                **tool = parsed;
                true
            }
            (
                TimelineItem::Plan(existing),
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Plan(plan),
                    ..
                }),
            ) => {
                let key = existing.key.clone();
                *existing = PlanRow::from_wire(key, Some(id), None, &plan);
                true
            }
            (
                TimelineItem::Compaction(existing),
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Compaction(c),
                    ..
                }),
            ) => {
                let key = existing.key.clone();
                *existing = CompactionRow::from_wire(key, Some(id), None, &c);
                true
            }
            (TimelineItem::User(user), EntryData::Prompt { prompt }) => {
                user.prompt = prompt;
                user.full = None;
                true
            }
            (
                TimelineItem::TaskResult(existing),
                EntryData::TaskResult {
                    task,
                    text,
                    outcome,
                },
            ) => {
                let key = existing.key.clone();
                *existing = TaskResultRow::new(key, Some(id), None, task, &text, outcome);
                true
            }
            _ => false,
        };
        if changed {
            self.touch_item(index);
            self.bump_committed_full_rev();
        }
        changed
    }

    /// Folds one committed entry into [`Self::items`], returning `true` if an
    /// earlier committed item was mutated in place (`ToolUpdate`,
    /// plan/compaction merge) rather than purely appended.
    fn fold_entry(&mut self, entry: &Entry) -> bool {
        let is_turn_start = viz_protocol::starts_turn(&entry.data);
        let record_leading = match self.leading_prefix {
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
        };

        let Entry { id, full, data, .. } = entry;
        let mutated_existing = match data {
            EntryData::Prompt { prompt } => {
                let steered = self.acp_turn.is_some() && !self.ended_run;
                if !prompt.text.trim().is_empty() || !prompt.refs.is_empty() {
                    self.message_rows.insert(*id, format!("e{id}-0-row"));
                    let index = self.push_item(TimelineItem::User(User {
                        key: format!("e{id}-0"),
                        entry_id: Some(*id),
                        full: *full,
                        prompt: prompt.clone(),
                        steered,
                    }));
                    self.entry_indices.insert(*id, index);
                }
                self.start(*id, steered);
                false
            }
            EntryData::Continued | EntryData::Resumed => {
                self.push_item(TimelineItem::Continued {
                    key: format!("e{id}"),
                    resumed: matches!(data, EntryData::Resumed),
                });
                self.start(*id, false);
                false
            }
            EntryData::TaskResult {
                task,
                text,
                outcome,
            } => {
                self.message_rows.insert(*id, format!("e{id}"));
                let index = self.push_item(TimelineItem::TaskResult(TaskResultRow::new(
                    format!("e{id}"),
                    Some(*id),
                    *full,
                    *task,
                    text,
                    outcome.clone(),
                )));
                self.entry_indices.insert(*id, index);
                self.start(*id, false);
                false
            }
            EntryData::ToolUpdate { entry, record } => {
                self.update_tool(*entry, *id, record, *full);
                true
            }
            EntryData::Transcript(entry) => self.transcript_entry(*id, *full, entry),
            EntryData::Run(end) => {
                self.finish_run(*id, end);
                false
            }
        };

        if record_leading && !is_turn_start {
            self.leading_item_count = self.items.len();
        }
        mutated_existing
    }

    fn transcript_entry(
        &mut self,
        id: EntryId,
        full: Option<u64>,
        entry: &TranscriptEntry,
    ) -> bool {
        match &entry.body {
            Body::Text(segment) | Body::Thought(segment) => {
                self.commit_text(&entry.key, segment, matches!(entry.body, Body::Thought(_)));
                if let Some(item) = self.items.last() {
                    self.message_rows.insert(id, item.key().to_owned());
                }
                false
            }
            Body::Tool(record) => {
                let mut tool = project_tool(self.acp_turn.as_deref(), record, full.is_none());
                tool.entry = Some(id);
                tool.full = full;
                self.committed_turn_tools.insert(record.id.clone());
                self.message_rows.insert(id, tool.key.clone());
                let index = self.push_item(TimelineItem::Tool(Box::new(tool)));
                self.entry_indices.insert(id, index);
                false
            }
            Body::Plan(plan) => {
                let projected = PlanRow::from_wire(format!("e{id}"), Some(id), full, plan);
                if let Some((prev_id, index)) = &self.plan
                    && *prev_id == plan.id
                    && let Some(TimelineItem::Plan(existing)) = self.items.get_mut(*index)
                {
                    let index = *index;
                    existing.entry_id = Some(id);
                    existing.full = full;
                    existing.data.at = projected.at.or(existing.at);
                    existing.data.content = projected.data.content;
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
            Body::Compaction(c) => {
                let projected = CompactionRow::from_wire(format!("e{id}"), Some(id), full, c);
                if let Some(offset) = self.items[self.acp_start..].iter().position(
                    |item| matches!(item, TimelineItem::Compaction(prev) if prev.id == c.id),
                ) {
                    let index = self.acp_start + offset;
                    if let TimelineItem::Compaction(existing) = &mut self.items[index] {
                        existing.entry_id = Some(id);
                        existing.full = full;
                        existing.data.status = projected.data.status;
                        existing.data.summary = projected.data.summary;
                        existing.data.error = projected.data.error;
                        existing.data.tokens_before =
                            projected.data.tokens_before.or(existing.tokens_before);
                        existing.data.tokens_after =
                            projected.data.tokens_after.or(existing.tokens_after);
                        existing.data.ended_at = projected.data.ended_at;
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
            Body::Media(m) => {
                self.push_item(TimelineItem::Media(MediaRow::from_wire(
                    format!("e{id}"),
                    Some(id),
                    full,
                    m,
                )));
                false
            }
        }
    }

    fn finish_run(&mut self, id: EntryId, end: &RunEnd) {
        let mut prose_parts = Vec::new();
        let mut started_at: Option<i64> = None;
        let mut ended_at: Option<i64> = None;
        let run_start = self.run_start.min(self.acp_start).min(self.items.len());
        let acp_start = self.acp_start.min(self.items.len());
        let mut abandoned = Vec::new();
        for (offset, item) in self.items[run_start..].iter_mut().enumerate() {
            let idx = run_start + offset;
            let in_final_segment = idx >= acp_start;
            match item {
                TimelineItem::Tool(tool) => {
                    if matches!(tool.status, ToolBadge::Pending | ToolBadge::Running) {
                        tool.status = ToolBadge::Abandoned;
                        abandoned.push(idx);
                    }
                    if in_final_segment {
                        started_at = min_opt(started_at, tool.record.started_at);
                        ended_at =
                            max_opt(ended_at, tool.record.ended_at.or(tool.record.started_at));
                    }
                }
                TimelineItem::Text {
                    text,
                    started_at: s,
                    ended_at: e,
                    ..
                } if in_final_segment => {
                    started_at = min_opt(started_at, *s);
                    ended_at = max_opt(ended_at, (*e).or(*s));
                    if !text.trim().is_empty() {
                        prose_parts.push(text.clone());
                    }
                }
                TimelineItem::Thinking {
                    started_at: s,
                    ended_at: e,
                    ..
                } if in_final_segment => {
                    started_at = min_opt(started_at, *s);
                    ended_at = max_opt(ended_at, (*e).or(*s));
                }
                TimelineItem::Compaction(c) if in_final_segment => {
                    started_at = min_opt(started_at, (c.started_at > 0).then_some(c.started_at));
                    ended_at = max_opt(ended_at, (c.ended_at > 0).then_some(c.ended_at));
                }
                _ => {}
            }
        }
        for idx in abandoned {
            self.touch_item(idx);
        }
        self.acp_turn = None;
        self.ended_run = true;
        self.committed_turn_tools.clear();
        self.plan = None;
        if let Some(text) = &end.error {
            self.push_item(TimelineItem::Notice {
                key: format!("e{id}"),
                failure: end.failure.clone(),
                text: text.clone(),
            });
        } else if let Some(reason) = end
            .stop_reason
            .as_ref()
            .filter(|reason| !matches!(reason, StopReason::EndTurn | StopReason::Steered))
        {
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
    }

    fn update_tool(
        &mut self,
        target: EntryId,
        payload_id: EntryId,
        record: &ToolCall,
        full: Option<u64>,
    ) {
        let Some(&index) = self.entry_indices.get(&target) else {
            self.orphan_updates
                .insert(target, (payload_id, record.clone(), full));
            return;
        };
        if let Some(TimelineItem::Tool(tool)) = self.items.get_mut(index) {
            let mut updated = project_tool(None, record, full.is_none());
            if tool.status == ToolBadge::Abandoned
                && matches!(updated.status, ToolBadge::Pending | ToolBadge::Running)
            {
                updated.status = ToolBadge::Abandoned;
            }
            updated.key.clone_from(&tool.key);
            updated.entry = Some(payload_id);
            updated.full = full;
            **tool = updated;
            self.entry_indices.insert(payload_id, index);
            self.touch_item(index);
        }
    }

    fn start(&mut self, id: EntryId, steered: bool) {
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

    fn commit_text(&mut self, key: &str, segment: &Segment, thinking: bool) {
        self.acp_text_index = text_index(key);
        if self.items.len() > self.acp_start {
            let last_idx = self.items.len() - 1;
            let merged = match (thinking, self.items.get_mut(last_idx)) {
                (
                    true,
                    Some(TimelineItem::Thinking {
                        message: prev_msg,
                        text: prev,
                        started_at: ps,
                        ended_at: pe,
                        ..
                    }),
                )
                | (
                    false,
                    Some(TimelineItem::Text {
                        message: prev_msg,
                        text: prev,
                        started_at: ps,
                        ended_at: pe,
                        ..
                    }),
                ) if same_message(prev_msg, &segment.message) => {
                    if prev_msg.is_empty() && !segment.message.is_empty() {
                        prev_msg.clone_from(&segment.message);
                    }
                    prev.push_str(&segment.text);
                    *ps = min_opt(*ps, segment.started_at);
                    *pe = max_opt(*pe, segment.ended_at);
                    true
                }
                _ => false,
            };
            if merged {
                self.touch_item(last_idx);
                return;
            }
        }
        self.push_item(TimelineItem::from_segment(
            key.to_owned(),
            segment.clone(),
            thinking,
        ));
    }
}

fn same_message(a: &str, b: &str) -> bool {
    a == b || a.is_empty() || b.is_empty()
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

fn preceding_committed_text<'a>(
    items: &'a [TimelineItem],
    acp_start: usize,
    thinking: bool,
    live_message: &str,
) -> Option<(&'a str, &'a str, Option<i64>)> {
    let settled = items.last().filter(|_| items.len() > acp_start)?;
    match (thinking, settled) {
        (
            false,
            TimelineItem::Text {
                key,
                message,
                text,
                started_at,
                ..
            },
        )
        | (
            true,
            TimelineItem::Thinking {
                key,
                message,
                text,
                started_at,
                ..
            },
        ) if same_message(message, live_message) => {
            Some((key.as_str(), text.as_str(), *started_at))
        }
        _ => None,
    }
}

fn min_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

fn max_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    }
}

fn text_index(key: &str) -> Option<usize> {
    key.rsplit_once(':')?.1.parse().ok()
}

#[cfg(test)]
mod tests {
    use viz_protocol::{
        Plan, PlanContent, PlanEntry, PlanPriority, PlanStatus, Prompt, ToolCallStatus, ToolPayload,
    };

    use super::*;

    fn id(n: u128) -> EntryId {
        EntryId::from_u128(n)
    }

    fn entry(n: u128, data: EntryData) -> Entry {
        Entry {
            rev: 0,
            id: id(n),
            full: None,
            data,
        }
    }

    fn text_chunk(key: &str, order: u64, message: &str, text: &str) -> TranscriptEntry {
        TranscriptEntry {
            key: key.into(),
            order,
            body: Body::Text(Segment {
                text: text.into(),
                message: message.into(),
                started_at: None,
                ended_at: None,
            }),
        }
    }

    fn tool(
        key: &str,
        order: u64,
        call_id: &str,
        status: ToolCallStatus,
        output: Option<&str>,
    ) -> TranscriptEntry {
        TranscriptEntry {
            key: key.into(),
            order,
            body: Body::Tool(Box::new(ToolCall {
                payload: ToolPayload::Other { summary: None },
                id: call_id.into(),
                title: "tool".into(),
                name: None,
                kind: None,
                status,
                locations: Vec::new(),
                arguments: None,
                display_output: output.map(str::to_owned),
                raw_input: None,
                raw_output: None,
                content: Vec::new(),
                terminals: Vec::new(),
                started_at: None,
                ended_at: None,
                exit: None,
                review: None,
                meta: None,
            })),
        }
    }

    #[test]
    fn coalesces_split_message_segments_across_committed_and_live_tail() {
        let mut transcript = Transcript::default();
        let p = entry(
            1,
            EntryData::Prompt {
                prompt: Prompt::new("show table"),
            },
        );
        let turn = id(1).to_string();
        let c1 = entry(
            2,
            EntryData::Transcript(text_chunk(
                &format!("{turn}:0"),
                0,
                &format!("{turn}:0"),
                "| A | B |\n| - | - |\n| 1 | b",
            )),
        );
        transcript.append([&p, &c1]);
        assert_eq!(transcript.items.len(), 2);
        let rev_after_first = transcript.item_rev(1);

        // Live streaming second chunk continues the same message seamlessly.
        transcript.apply_live_delta(LiveDelta {
            turn: Some(turn.clone()),
            upsert: vec![text_chunk(
                &format!("{turn}:1"),
                1,
                &format!("{turn}:0"),
                "efore end |",
            )],
            append: Vec::new(),
            remove: Vec::new(),
        });
        assert_eq!(
            transcript.displayed_history().len(),
            1,
            "committed prefix should fold into leading live item"
        );
        assert_eq!(transcript.acp_partial.len(), 1);
        let TimelineItem::Text { text, .. } = &transcript.acp_partial[0] else {
            panic!("expected live text");
        };
        assert_eq!(text, "| A | B |\n| - | - |\n| 1 | before end |");

        // Once the second chunk commits, both merge into one committed item and
        // the live preview disappears.
        let c2 = entry(
            3,
            EntryData::Transcript(text_chunk(
                &format!("{turn}:1"),
                1,
                &format!("{turn}:0"),
                "efore end |",
            )),
        );
        transcript.append([&c2]);
        assert!(transcript.acp_partial.is_empty());
        assert_eq!(transcript.items.len(), 2);
        assert!(
            transcript.item_rev(1) > rev_after_first,
            "per-item rev must advance when a segment coalesces"
        );
        let TimelineItem::Text { text, .. } = &transcript.items[1] else {
            panic!("expected committed text");
        };
        assert_eq!(text, "| A | B |\n| - | - |\n| 1 | before end |");
    }

    #[test]
    fn coalesces_split_message_across_prepended_page_boundary() {
        let newer = EntryPage {
            entries: vec![entry(
                2,
                EntryData::Transcript(text_chunk("t:1", 1, "t:0", "efore")),
            )],
            before: Some(id(2)),
            after: None,
        };
        let mut transcript = Transcript::from_entries(&newer.entries, newer.before);

        let older = EntryPage {
            entries: vec![entry(
                1,
                EntryData::Transcript(text_chunk("t:0", 0, "t:0", "b")),
            )],
            before: None,
            after: None,
        };
        transcript.prepend(&older);
        assert_eq!(transcript.items.len(), 1);
        let TimelineItem::Text { text, .. } = &transcript.items[0] else {
            panic!("expected coalesced text");
        };
        assert_eq!(text, "before");
    }

    #[test]
    fn replays_orphaned_tool_updates_when_older_page_loads() {
        let mut update = entry(
            3,
            EntryData::ToolUpdate {
                entry: id(1),
                record: match tool("t:0", 0, "call-1", ToolCallStatus::Completed, Some("done")).body
                {
                    Body::Tool(call) => call,
                    _ => unreachable!(),
                },
            },
        );
        update.full = Some(2_000);
        let mut transcript = Transcript::from_entries([&update], Some(id(3)));

        transcript.prepend(&EntryPage {
            entries: vec![entry(
                1,
                EntryData::Transcript(tool(
                    "t:0",
                    0,
                    "call-1",
                    ToolCallStatus::InProgress,
                    Some("running"),
                )),
            )],
            before: None,
            after: None,
        });
        let TimelineItem::Tool(tool_row) = &transcript.items[0] else {
            panic!("expected tool");
        };
        assert_eq!(tool_row.status, ToolBadge::Done);
        assert_eq!(tool_row.output, "done");
        assert_eq!(transcript.items[0].partial_entry(), Some((id(3), 2_000)));
    }

    #[test]
    fn detached_history_uses_a_revision_received_before_its_page() {
        let mut window = Transcript::from_entries([&entry(1, EntryData::Continued)], None);
        let original = entry(
            2,
            EntryData::Transcript(tool(
                "t:0",
                0,
                "call-1",
                ToolCallStatus::InProgress,
                Some("running"),
            )),
        );
        let revised = Entry {
            rev: 1,
            full: Some(2_000),
            data: EntryData::Transcript(tool(
                "t:0",
                0,
                "call-1",
                ToolCallStatus::Completed,
                Some("done"),
            )),
            ..original.clone()
        };

        window.revise(&[revised]);
        assert_eq!(
            window.items.len(),
            1,
            "a detached window must not jump forward"
        );
        window.append([&original]);
        assert!(!window.apply_hydration(original.id, 0, original.data));
        let TimelineItem::Tool(tool) = &window.items[1] else {
            panic!("expected the tool after its page loads");
        };
        assert_eq!(tool.status, ToolBadge::Done);
        assert_eq!(tool.output, "done");
    }

    #[test]
    fn deduplicates_plan_revisions_and_ignores_stale_hydration() {
        let make_plan = |entry_n: u64, label: &str, full: Option<u64>| Entry {
            rev: 0,
            id: id(u128::from(entry_n)),
            full,
            data: EntryData::Transcript(TranscriptEntry {
                key: format!("t:{entry_n}"),
                order: entry_n,
                body: Body::Plan(Plan {
                    id: Some("main".into()),
                    at: None,
                    content: PlanContent::Items {
                        entries: vec![PlanEntry {
                            content: label.into(),
                            priority: PlanPriority::Medium,
                            status: PlanStatus::InProgress,
                        }],
                    },
                }),
            }),
        };
        let mut transcript = Transcript::default();
        let rev1 = make_plan(1, "v1", Some(1_000));
        let rev2 = make_plan(2, "v2", Some(2_000));
        transcript.append([&rev1, &rev2]);
        assert_eq!(transcript.items.len(), 1);
        assert_eq!(transcript.items[0].partial_entry(), Some((id(2), 2_000)));

        // Stale hydration for rev1 must be ignored.
        assert!(!transcript.apply_loaded_entry(id(1), rev1.data.clone()));
        // Hydration for current rev2 succeeds and clears `full`.
        assert!(transcript.apply_loaded_entry(id(2), rev2.data.clone()));
        assert_eq!(transcript.items[0].partial_entry(), None);
    }

    #[test]
    fn append_is_idempotent_and_preserves_hydrated_entries() {
        let mut trimmed = entry(
            1,
            EntryData::Transcript(tool(
                "t:0",
                0,
                "c1",
                ToolCallStatus::Completed,
                Some("prefix"),
            )),
        );
        trimmed.full = Some(2_000);
        let mut transcript = Transcript::default();
        transcript.append([&trimmed]);
        assert!(transcript.apply_loaded_entry(
            id(1),
            EntryData::Transcript(tool(
                "t:0",
                0,
                "c1",
                ToolCallStatus::Completed,
                Some("full output"),
            )),
        ));

        let second = entry(
            2,
            EntryData::Transcript(text_chunk("t:1", 1, "t:1", "next")),
        );
        transcript.append([&trimmed, &second]);
        assert_eq!(transcript.items.len(), 2);
        let TimelineItem::Tool(t) = &transcript.items[0] else {
            panic!("expected tool");
        };
        assert_eq!(t.output, "full output");
        assert_eq!(t.full, None);
    }
}
