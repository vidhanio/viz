//! In-memory mirror of one environment's workspace.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use viz_protocol::{
    BotInfo, DeltaKind, Entry, EntryCursor, EntryData, EntryId, EntryPage, HarnessInfo,
    HarnessOption, HarnessPresence, SlashCommand, SubscriptionId, SubscriptionUsage,
    ThreadBaseline, ThreadDetail, ThreadEvent, ThreadId, ThreadLiveState, ThreadStatus,
    ThreadSummary, ToolCall, TurnStatus, TurnSummary, WorkspaceSnapshot,
};

use crate::{
    presentation::{TOOL_OUTPUT_PREVIEW_LINES, ToolOutputPreview},
    turns::{TurnGroup, contains_turn, find_turn, group_turns},
};

/// Ephemeral streaming text for one entry, split by delta kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayEntry {
    text: String,
    thought: String,
    tool_output: String,
}

impl OverlayEntry {
    #[must_use]
    pub fn text(&self, kind: DeltaKind) -> &str {
        match kind {
            DeltaKind::Text => &self.text,
            DeltaKind::Thought => &self.thought,
            DeltaKind::ToolOutput => &self.tool_output,
        }
    }

    fn append(&mut self, kind: DeltaKind, chunk: &str) {
        match kind {
            DeltaKind::Text => self.text.push_str(chunk),
            DeltaKind::Thought => self.thought.push_str(chunk),
            DeltaKind::ToolOutput => self.tool_output.push_str(chunk),
        }
    }
}

/// Live `StreamDelta` overlay for one open thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamOverlay {
    entries: BTreeMap<EntryId, OverlayEntry>,
}

impl StreamOverlay {
    /// Appends `chunk` to the live text for `(entry_id, kind)`.
    pub fn push(&mut self, entry_id: EntryId, kind: DeltaKind, chunk: &str) {
        self.entries
            .entry(entry_id)
            .or_default()
            .append(kind, chunk);
    }

    /// Removes all streaming text for `entry_id`; returns whether any existed.
    pub fn clear_entry(&mut self, entry_id: &EntryId) -> bool {
        self.entries.remove(entry_id).is_some()
    }

    /// Removes every streaming entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Streaming text for `entry_id`, if any.
    #[must_use]
    pub fn get(&self, entry_id: &EntryId) -> Option<&OverlayEntry> {
        self.entries.get(entry_id)
    }

    /// Iterates over streaming entries in entry-id order.
    pub fn iter(&self) -> impl Iterator<Item = (&EntryId, &OverlayEntry)> {
        self.entries.iter()
    }

    /// Whether no streaming chunks are buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Committed transcript payload loaded for a thread.
#[derive(Debug, Clone)]
struct Transcript {
    entries: Vec<Entry>,
    turns: Vec<TurnSummary>,
    has_more_older: bool,
}

/// Where a loaded thread's view stands in its subscription's event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncCursor {
    subscription: SubscriptionId,
    revision: u64,
}

/// What applying one subscribed thread event did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadSync {
    /// The event was the next revision and is applied.
    Applied,
    /// The event belongs to another subscription, repeats an applied
    /// revision, or names a thread that is not loaded.
    Ignored,
    /// Revisions were skipped; the thread needs a fresh baseline.
    Gap,
}

/// A loaded thread: its live detail, committed transcript, and stream overlay.
#[derive(Debug, Clone)]
pub struct ThreadView {
    detail: Arc<ThreadDetail>,
    transcript: Arc<Transcript>,
    overlay: StreamOverlay,
    sync: SyncCursor,
}

impl ThreadView {
    /// Installs a `thread.subscribe` baseline, including any in-flight
    /// streamed text.
    pub(crate) fn from_baseline(baseline: ThreadBaseline) -> Self {
        let ThreadBaseline {
            subscription_id,
            revision,
            detail,
            entries,
            turns,
            overlay,
            has_more,
        } = baseline;
        let mut view = Self {
            detail: Arc::from(detail),
            transcript: Arc::new(Transcript {
                entries,
                turns: Vec::new(),
                has_more_older: has_more,
            }),
            overlay: StreamOverlay::default(),
            sync: SyncCursor {
                subscription: subscription_id,
                revision,
            },
        };
        for turn in turns {
            view.merge_turn(turn);
        }
        view.merge_live_turns();
        if let Some(streamed) = overlay {
            view.overlay
                .push(streamed.entry_id, streamed.kind, &streamed.text);
        }
        view
    }

    /// Applies one subscribed event if it is this view's next revision.
    fn apply_event(
        &mut self,
        subscription: &SubscriptionId,
        revision: u64,
        change: ThreadEvent,
    ) -> ThreadSync {
        if *subscription != self.sync.subscription || revision <= self.sync.revision {
            return ThreadSync::Ignored;
        }
        if revision != self.sync.revision + 1 {
            return ThreadSync::Gap;
        }
        self.sync.revision = revision;
        match change {
            ThreadEvent::EntryUpserted { entry } => {
                self.upsert_entry(entry);
            }
            ThreadEvent::TurnUpserted { turn } => self.apply_turn(turn),
            ThreadEvent::StreamDelta {
                entry_id,
                kind,
                chunk,
            } => self.overlay.push(entry_id, kind, &chunk),
            ThreadEvent::Live {
                state,
                presence,
                available_options,
                commands,
            } => self.apply_live(state, presence, available_options, commands),
            ThreadEvent::Notice { .. } => {}
        }
        ThreadSync::Applied
    }

    /// Full live thread detail.
    #[must_use]
    pub fn detail(&self) -> &ThreadDetail {
        self.detail.as_ref()
    }

    /// Committed transcript entries ordered ascending by sequence number.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.transcript.entries
    }

    /// Known turn summaries, including the running and queued turns.
    #[must_use]
    pub fn turns(&self) -> &[TurnSummary] {
        &self.transcript.turns
    }

    /// Whether older transcript entries exist before [`Self::entries`].
    #[must_use]
    pub fn has_more_older(&self) -> bool {
        self.transcript.has_more_older
    }

    /// Ephemeral streaming overlay for this thread.
    #[must_use]
    pub const fn overlay(&self) -> &StreamOverlay {
        &self.overlay
    }

    /// Entry prose or reasoning with its streaming overlay appended.
    #[must_use]
    pub fn composed_text(&self, entry: &Entry) -> String {
        let (kind, base) = match &entry.data {
            EntryData::Text { text } => (DeltaKind::Text, text.as_str()),
            EntryData::Thought { text } => (DeltaKind::Thought, text.as_str()),
            EntryData::Prompt { .. }
            | EntryData::Tool(_)
            | EntryData::Error { .. }
            | EntryData::Compaction { .. }
            | EntryData::TaskResult { .. }
            | EntryData::Plan { .. } => return String::new(),
        };
        let mut text = base.to_owned();
        if let Some(overlay) = self.overlay.get(&entry.id) {
            text.push_str(overlay.text(kind));
        }
        text
    }

    /// Tool output including its streaming overlay, bounded for preview.
    #[must_use]
    pub fn tool_output_preview(&self, entry_id: &EntryId, call: &ToolCall) -> ToolOutputPreview {
        let mut output = call.output.clone().unwrap_or_default();
        if let Some(overlay) = self.overlay.get(entry_id) {
            output.push_str(overlay.text(DeltaKind::ToolOutput));
        }
        if output.is_empty() {
            return ToolOutputPreview::default();
        }
        let total = output.split('\n').count();
        let lines: Vec<String> = output
            .split('\n')
            .take(TOOL_OUTPUT_PREVIEW_LINES)
            .map(ToOwned::to_owned)
            .collect();
        let omitted = total.saturating_sub(TOOL_OUTPUT_PREVIEW_LINES);
        ToolOutputPreview {
            lines,
            omitted,
            truncated: call.truncated,
        }
    }

    /// Overlay entries that have no committed transcript entry yet.
    pub fn streamed_entries(&self) -> impl Iterator<Item = (&EntryId, &OverlayEntry)> {
        self.overlay
            .iter()
            .filter(|(id, _)| !self.entries().iter().any(|entry| &entry.id == *id))
    }

    /// Transcript grouped by turn, including running and queued turns that do
    /// not have entries yet.
    #[must_use]
    pub fn turn_groups(&self) -> Vec<TurnGroup<'_>> {
        let mut groups = group_turns(&self.transcript.entries, &self.transcript.turns);
        let pending = self
            .detail
            .running_turn
            .iter()
            .chain(self.detail.queued_turns.iter());
        for turn in pending {
            if contains_turn(&groups, &turn.id) {
                continue;
            }
            let summary = find_turn(&self.transcript.turns, &turn.id).unwrap_or(turn);
            groups.push(TurnGroup {
                turn_id: Some(&summary.id),
                summary: Some(summary),
                entries: Vec::new(),
            });
        }
        groups
    }

    /// Takes a workspace summary's metadata (title, settings, flags) while
    /// keeping the view's live status, which only this view's own revisioned
    /// events and baseline own.
    fn adopt_summary(&mut self, summary: &ThreadSummary) {
        let detail = Arc::make_mut(&mut self.detail);
        let status = detail.summary.status;
        detail.summary.clone_from(summary);
        detail.summary.status = status;
    }

    pub(crate) fn update_detail(&mut self, detail: ThreadDetail) {
        self.detail = Arc::new(detail);
        self.merge_live_turns();
    }

    pub(crate) fn apply_turn(&mut self, turn: TurnSummary) {
        self.merge_turn(turn.clone());
        let Self {
            detail, overlay, ..
        } = self;
        let detail = Arc::make_mut(detail);
        match turn.status {
            TurnStatus::Running => {
                detail.running_turn = Some(turn.clone());
                detail.queued_turns.retain(|queued| queued.id != turn.id);
            }
            TurnStatus::Queued => {
                if !detail
                    .queued_turns
                    .iter()
                    .any(|queued| queued.id == turn.id)
                {
                    detail.queued_turns.push(turn);
                }
            }
            TurnStatus::Completed
            | TurnStatus::Failed
            | TurnStatus::Cancelled
            | TurnStatus::Interrupted => {
                if detail
                    .running_turn
                    .as_ref()
                    .is_some_and(|running| running.id == turn.id)
                {
                    detail.running_turn = None;
                    overlay.clear();
                }
                detail.queued_turns.retain(|queued| queued.id != turn.id);
            }
        }
    }

    pub(crate) fn prepend_page(&mut self, page: EntryPage) {
        let EntryPage {
            mut entries,
            turns,
            has_more,
        } = page;
        let transcript = Arc::make_mut(&mut self.transcript);
        entries.append(&mut transcript.entries);
        transcript.entries = entries;
        for turn in turns {
            merge_turn_in(transcript, turn);
        }
        transcript.has_more_older = has_more;
    }

    pub(crate) fn upsert_entry(&mut self, entry: Entry) -> bool {
        let overlay_changed = self.overlay.clear_entry(&entry.id);
        let transcript = Arc::make_mut(&mut self.transcript);
        if let Some(index) = transcript
            .entries
            .iter()
            .position(|existing| existing.id == entry.id)
        {
            transcript.entries[index] = entry;
            return true;
        }
        if transcript.has_more_older
            && transcript
                .entries
                .first()
                .is_some_and(|first| entry.seq < first.seq)
        {
            return overlay_changed;
        }
        let position = transcript
            .entries
            .partition_point(|existing| existing.seq <= entry.seq);
        transcript.entries.insert(position, entry);
        true
    }

    fn apply_live(
        &mut self,
        state: ThreadLiveState,
        presence: HarnessPresence,
        available_options: Option<Vec<HarnessOption>>,
        commands: Option<Vec<SlashCommand>>,
    ) {
        let status = state.status();
        let detail = Arc::make_mut(&mut self.detail);
        detail.summary.status = status;
        detail.presence = presence;
        detail.pending_question = match state {
            ThreadLiveState::WaitingQuestion { question } => Some(question),
            ThreadLiveState::Idle | ThreadLiveState::Working | ThreadLiveState::Error => None,
        };
        if let Some(options) = available_options {
            detail.available_options = options;
        }
        if let Some(commands) = commands {
            detail.commands = commands;
        }
        if matches!(status, ThreadStatus::Idle | ThreadStatus::Error) {
            self.overlay.clear();
        }
    }

    fn merge_live_turns(&mut self) {
        let live: Vec<TurnSummary> = self
            .detail
            .running_turn
            .iter()
            .chain(self.detail.queued_turns.iter())
            .cloned()
            .collect();
        for turn in live {
            self.merge_turn(turn);
        }
    }

    fn merge_turn(&mut self, turn: TurnSummary) {
        merge_turn_in(Arc::make_mut(&mut self.transcript), turn);
    }
}

fn merge_turn_in(transcript: &mut Transcript, turn: TurnSummary) {
    match transcript
        .turns
        .iter_mut()
        .find(|existing| existing.id == turn.id)
    {
        Some(existing) => *existing = turn,
        None => transcript.turns.push(turn),
    }
}

/// Threads grouped by repository for frontend navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoGroup<'a> {
    pub repo: &'a str,
    pub label: &'a str,
    pub pinned: bool,
    pub threads: Vec<&'a ThreadSummary>,
}

/// In-memory workspace for one environment.
#[derive(Debug, Clone, Default)]
pub struct Workspace {
    snapshot: Option<Arc<WorkspaceSnapshot>>,
    threads: BTreeMap<ThreadId, Arc<ThreadView>>,
}

impl Workspace {
    /// Latest server workspace snapshot, once connected.
    #[must_use]
    pub fn snapshot(&self) -> Option<&WorkspaceSnapshot> {
        self.snapshot.as_deref()
    }

    /// Thread summaries from the latest snapshot.
    #[must_use]
    pub fn threads(&self) -> &[ThreadSummary] {
        self.snapshot
            .as_deref()
            .map_or(&[], |snapshot| snapshot.threads.as_slice())
    }

    /// Harness catalog from the latest snapshot.
    #[must_use]
    pub fn harnesses(&self) -> &[HarnessInfo] {
        self.snapshot
            .as_deref()
            .map_or(&[], |snapshot| snapshot.harnesses.as_slice())
    }

    /// Bot catalog from the latest snapshot.
    #[must_use]
    pub fn bots(&self) -> &[BotInfo] {
        self.snapshot
            .as_deref()
            .map_or(&[], |snapshot| snapshot.bots.as_slice())
    }

    /// Subscription usage limits from the latest snapshot or update event.
    #[must_use]
    pub fn subscriptions(&self) -> &[SubscriptionUsage] {
        self.snapshot
            .as_deref()
            .map_or(&[], |snapshot| snapshot.subscriptions.as_slice())
    }

    pub(crate) fn apply_subscriptions(&mut self, subscriptions: Vec<SubscriptionUsage>) {
        if let Some(snapshot) = &mut self.snapshot {
            Arc::make_mut(snapshot).subscriptions = subscriptions;
        }
    }

    pub(crate) fn apply_harnesses(&mut self, harnesses: Vec<HarnessInfo>) {
        if let Some(snapshot) = &mut self.snapshot {
            Arc::make_mut(snapshot).harnesses = harnesses;
        }
    }

    /// Inserts or replaces one thread summary in place.
    ///
    /// Workspace summaries (this list, which drives the sidebar) are owned by
    /// snapshots, thread baselines, and `ThreadSummaryUpserted`; a loaded
    /// view's live status is owned by its baseline and `ThreadEvent::Live`.
    /// Workspace and thread events travel on independent streams with no
    /// relative order, so neither ever overwrites the other's status.
    pub(crate) fn upsert_summary(&mut self, summary: ThreadSummary) {
        if let Some(view) = self.threads.get_mut(&summary.id) {
            Arc::make_mut(view).adopt_summary(&summary);
        }
        let Some(snapshot) = &mut self.snapshot else {
            return;
        };
        let threads = &mut Arc::make_mut(snapshot).threads;
        match threads
            .iter_mut()
            .find(|existing| existing.id == summary.id)
        {
            Some(existing) => *existing = summary,
            None => threads.push(summary),
        }
    }

    /// Summary for one thread from the latest snapshot.
    #[must_use]
    pub fn thread_summary(&self, id: &ThreadId) -> Option<&ThreadSummary> {
        self.threads().iter().find(|summary| &summary.id == id)
    }

    /// Threads grouped by repository. Pinned repositories come first in
    /// configured order even when they have no threads; remaining repositories
    /// follow by most recent thread activity, tie-broken by path. Threads
    /// within each group are ordered newest first, and each label is the
    /// repository directory's basename.
    #[must_use]
    pub fn repo_groups(&self) -> Vec<RepoGroup<'_>> {
        let Some(snapshot) = self.snapshot() else {
            return Vec::new();
        };
        let mut by_repo: BTreeMap<&str, Vec<&ThreadSummary>> = BTreeMap::new();
        for thread in &snapshot.threads {
            by_repo
                .entry(thread.repo.as_str())
                .or_default()
                .push(thread);
        }
        for threads in by_repo.values_mut() {
            threads.sort_by(|left, right| {
                right
                    .updated_at
                    .cmp(&left.updated_at)
                    .then_with(|| right.id.cmp(&left.id))
            });
        }
        let mut pinned_seen = BTreeSet::new();
        let mut groups = Vec::with_capacity(by_repo.len().max(snapshot.pinned_repos.len()));
        for repo in &snapshot.pinned_repos {
            let repo = repo.as_str();
            if !pinned_seen.insert(repo) {
                continue;
            }
            let threads = by_repo.remove(repo).unwrap_or_default();
            groups.push(RepoGroup {
                repo,
                label: repo_label(repo),
                pinned: true,
                threads,
            });
        }
        let mut remaining: Vec<(&str, Vec<&ThreadSummary>)> = by_repo.into_iter().collect();
        remaining.sort_by(|(left_repo, left_threads), (right_repo, right_threads)| {
            let left_activity = left_threads
                .first()
                .map_or(i64::MIN, |thread| thread.updated_at);
            let right_activity = right_threads
                .first()
                .map_or(i64::MIN, |thread| thread.updated_at);
            right_activity
                .cmp(&left_activity)
                .then_with(|| left_repo.cmp(right_repo))
        });
        groups.extend(remaining.into_iter().map(|(repo, threads)| RepoGroup {
            repo,
            label: repo_label(repo),
            pinned: false,
            threads,
        }));
        groups
    }

    /// Loaded detail and entries for an open thread.
    #[must_use]
    pub fn thread(&self, id: &ThreadId) -> Option<&ThreadView> {
        self.threads.get(id).map(Arc::as_ref)
    }

    pub(crate) fn loaded_thread_ids(&self) -> Vec<ThreadId> {
        self.threads.keys().cloned().collect()
    }

    pub(crate) fn replace_snapshot(&mut self, snapshot: WorkspaceSnapshot) {
        let snapshot = Arc::new(snapshot);
        self.threads.retain(|thread_id, view| {
            let Some(summary) = snapshot
                .threads
                .iter()
                .find(|summary| &summary.id == thread_id)
            else {
                return false;
            };
            Arc::make_mut(view).adopt_summary(summary);
            true
        });
        self.snapshot = Some(snapshot);
    }

    /// Installs a thread view from a fresh subscription baseline, reconciling
    /// its workspace summary with the baseline's live detail.
    pub(crate) fn insert_thread(&mut self, id: ThreadId, view: ThreadView) {
        let summary = view.detail.summary.clone();
        if let Some(snapshot) = &mut self.snapshot {
            let threads = &mut Arc::make_mut(snapshot).threads;
            match threads.iter_mut().find(|existing| existing.id == id) {
                Some(existing) => *existing = summary,
                None => threads.push(summary),
            }
        }
        self.threads.insert(id, Arc::new(view));
    }

    pub(crate) fn remove_thread(&mut self, id: &ThreadId) {
        self.threads.remove(id);
        if let Some(snapshot) = &mut self.snapshot {
            let snapshot = Arc::make_mut(snapshot);
            snapshot.threads.retain(|summary| &summary.id != id);
        }
    }

    pub(crate) fn unload_thread(&mut self, id: &ThreadId) {
        self.threads.remove(id);
    }

    pub(crate) fn update_detail(&mut self, id: &ThreadId, detail: ThreadDetail) {
        if let Some(view) = self.threads.get_mut(id) {
            Arc::make_mut(view).update_detail(detail);
        }
    }

    pub(crate) fn apply_turn(&mut self, turn: TurnSummary) -> bool {
        let Some(view) = self.threads.get_mut(&turn.thread_id) else {
            return false;
        };
        Arc::make_mut(view).apply_turn(turn);
        true
    }

    pub(crate) fn prepend_page(&mut self, id: &ThreadId, page: EntryPage) {
        if let Some(view) = self.threads.get_mut(id) {
            Arc::make_mut(view).prepend_page(page);
        }
    }

    /// Applies one subscribed thread event to its loaded view only; see
    /// [`Self::upsert_summary`] for why it never touches workspace summaries.
    pub(crate) fn apply_thread_event(
        &mut self,
        thread_id: &ThreadId,
        subscription: &SubscriptionId,
        revision: u64,
        change: ThreadEvent,
    ) -> ThreadSync {
        let Some(view) = self.threads.get_mut(thread_id) else {
            return ThreadSync::Ignored;
        };
        Arc::make_mut(view).apply_event(subscription, revision, change)
    }

    pub(crate) fn clear_overlays(&mut self) {
        for view in self.threads.values_mut() {
            let view = Arc::make_mut(view);
            if !view.overlay.is_empty() {
                view.overlay.clear();
            }
        }
    }
}

/// Cursor describing the oldest loaded entry, used when paging backwards.
pub(crate) fn older_cursor(entries: &[Entry]) -> Option<EntryCursor> {
    entries
        .first()
        .map(|entry| EntryCursor::Before { seq: entry.seq })
}

fn repo_label(repo: &str) -> &str {
    let trimmed = repo.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    if name.is_empty() { repo } else { name }
}
