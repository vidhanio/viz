//! Folds one turn's observed ACP output into committed entries and a live tail.

use std::collections::{HashMap, HashSet};

use agent_client_protocol::schema::MaybeUndefined;
use viz_protocol::EntryId;

use crate::{
    Body, Compaction, CompactionStatus, Entry, LiveTurn, Media, ObservedUpdate, Plan, PlanContent,
    PlanEntry, PlanPriority, PlanStatus, Segment, SessionMessageRecord, Sighting, TextKind,
    ToolCall, ToolPatch,
    schema::{
        CompactionStatus as AcpCompaction, CompactionSummaryChunk, CompactionUpdate, ContentBlock,
        MessageId, PlanEntryPriority, PlanEntryStatus, PlanUpdate, PlanUpdateContent, SessionId,
        SessionMessage, SessionMessageChunk, SessionUpdate, ToolCallStatus as AcpStatus,
    },
    tool::{ToolFields, block},
};

/// Commit streamed text at a chunk boundary once this many bytes accumulate.
const TEXT_RUN: usize = 4096;

/// A committed transcript entry or a report for a call the caller already
/// holds.
#[derive(Debug, Clone)]
pub enum Output {
    Entry { id: EntryId, entry: Box<Entry> },
    ToolPatch(Box<ToolPatch>),
}

/// One uncommitted entry's identity and typed payload.
#[derive(Debug, Clone)]
struct Pending<T> {
    id: EntryId,
    key: String,
    order: u64,
    body: T,
}

impl<T: IntoBody + Clone> Pending<T> {
    /// The entry a live turn shows.
    fn entry(&self) -> Entry {
        Entry {
            key: self.key.clone(),
            order: self.order,
            body: self.body.clone().into_body(),
        }
    }

    /// A complete committed snapshot under this entry's stable id.
    fn output(&self) -> Output {
        Output::Entry {
            id: self.id,
            entry: Box::new(self.entry()),
        }
    }

    /// A complete committed snapshot, consuming the pending payload.
    fn into_output(self) -> Output {
        Output::Entry {
            id: self.id,
            entry: Box::new(Entry {
                key: self.key,
                order: self.order,
                body: self.body.into_body(),
            }),
        }
    }
}

/// Converts a turn-local payload into its stored transcript body.
trait IntoBody {
    fn into_body(self) -> Body;
}

impl IntoBody for ToolCall {
    fn into_body(self) -> Body {
        Body::Tool(Box::new(self))
    }
}

impl IntoBody for Compaction {
    fn into_body(self) -> Body {
        Body::Compaction(self)
    }
}

impl IntoBody for SessionMessageRecord {
    fn into_body(self) -> Body {
        Body::SessionMessage(self)
    }
}

/// A live text run and which kind of message it belongs to.
#[derive(Debug, Clone)]
struct TextSegment {
    kind: TextKind,
    segment: Segment,
}

impl IntoBody for TextSegment {
    fn into_body(self) -> Body {
        match self.kind {
            TextKind::Text => Body::Text(self.segment),
            TextKind::Thought => Body::Thought(self.segment),
        }
    }
}

/// One report on a tool call.
struct ToolReport {
    id: String,
    fields: ToolFields,
    observed_at: i64,
    sighting: Sighting,
}

/// A message report: one streamed block, or the whole message so far.
struct Message {
    id: MessageId,
    content: MessageContent,
}

enum MessageContent {
    Chunk(Box<ContentBlock>),
    Whole(Vec<ContentBlock>),
}

impl Message {
    fn chunk(id: MessageId, block: ContentBlock) -> Self {
        Self {
            id,
            content: MessageContent::Chunk(Box::new(block)),
        }
    }

    fn upsert(id: MessageId, content: MaybeUndefined<Vec<ContentBlock>>) -> Self {
        let blocks = match content {
            MaybeUndefined::Value(blocks) => blocks,
            MaybeUndefined::Null | MaybeUndefined::Undefined => Vec::new(),
        };
        Self {
            id,
            content: MessageContent::Whole(blocks),
        }
    }
}

/// Folds a turn in observation order, using only the time on each update.
#[derive(Debug)]
pub struct Transcript {
    turn: String,
    tools: Vec<Pending<ToolCall>>,
    /// Compactions still under way.
    compactions: Vec<Pending<Compaction>>,
    /// Compactions committed this turn; harnesses repeat terminal reports.
    finished_compactions: HashSet<String>,
    /// In-flight inter-session messages awaiting the next boundary or turn end.
    session_messages: Vec<Pending<SessionMessageRecord>>,
    /// Latest committed state of inter-session messages emitted earlier in
    /// this turn, so subsequent upserts or chunks keep prior fields.
    committed_session_messages: HashMap<String, SessionMessageRecord>,
    /// Latest reported context window usage (`used` tokens) observed in this
    /// turn, used to populate compaction before/after token counts.
    latest_usage: Option<u64>,
    patched_tools: HashSet<String>,
    answer: String,
    prior_prose: String,
    next_order: u64,
    text: Option<Pending<TextSegment>>,
    /// The kind and key of the text message segments belong to.
    message: Option<(TextKind, String)>,
    /// The harness's id for the message being streamed, and its text so far.
    streaming: Option<(MessageId, String)>,
}

impl Transcript {
    /// Starts the fold with the caller's turn key.
    #[must_use]
    pub fn new(turn: String) -> Self {
        Self {
            turn,
            tools: Vec::new(),
            compactions: Vec::new(),
            finished_compactions: HashSet::new(),
            session_messages: Vec::new(),
            committed_session_messages: HashMap::new(),
            latest_usage: None,
            patched_tools: HashSet::new(),
            answer: String::new(),
            prior_prose: String::new(),
            next_order: 0,
            text: None,
            message: None,
            streaming: None,
        }
    }

    /// Seeds the latest context-window usage from the session snapshot before
    /// the turn observes any new usage updates.
    #[must_use]
    pub const fn with_usage(mut self, used: Option<u64>) -> Self {
        self.latest_usage = used;
        self
    }

    /// The last assistant message after the last tool call.
    #[must_use]
    pub fn answer(&self) -> &str {
        &self.answer
    }

    pub(crate) fn last_prose(&self) -> &str {
        if self.answer.is_empty() {
            &self.prior_prose
        } else {
            &self.answer
        }
    }

    /// Applies content updates and returns the entries and patches they commit.
    pub fn apply(&mut self, updates: Vec<ObservedUpdate>) -> Vec<Output> {
        let mut output = Vec::new();
        for ObservedUpdate {
            update,
            observed_at,
            sighting,
        } in updates
        {
            self.observe(update, observed_at, sighting, &mut output);
        }
        Self::coalesce_patches(output)
    }

    /// Coalesces reports for the same tool call within one batch, keeping the
    /// first report's identity and the last report's time.
    fn coalesce_patches(output: Vec<Output>) -> Vec<Output> {
        let mut positions: HashMap<String, usize> = HashMap::new();
        let mut merged: Vec<Output> = Vec::with_capacity(output.len());
        for output in output {
            let Output::ToolPatch(patch) = output else {
                merged.push(output);
                continue;
            };
            if let Some(&index) = positions.get(&patch.id) {
                let ToolPatch {
                    fields,
                    observed_at,
                    ..
                } = *patch;
                if let Output::ToolPatch(existing) = &mut merged[index] {
                    existing.fields.merge(fields);
                    existing.observed_at = observed_at;
                }
                continue;
            }
            positions.insert(patch.id.clone(), merged.len());
            merged.push(Output::ToolPatch(patch));
        }
        merged
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    fn observe(
        &mut self,
        update: SessionUpdate,
        observed_at: i64,
        sighting: Sighting,
        output: &mut Vec<Output>,
    ) {
        let (kind, message) = match update {
            SessionUpdate::AgentMessageChunk(chunk) => (
                TextKind::Text,
                Message::chunk(chunk.message_id, chunk.content),
            ),
            SessionUpdate::AgentThoughtChunk(chunk) => (
                TextKind::Thought,
                Message::chunk(chunk.message_id, chunk.content),
            ),
            SessionUpdate::AgentMessage(message) => (
                TextKind::Text,
                Message::upsert(message.message_id, message.content),
            ),
            SessionUpdate::AgentThought(thought) => (
                TextKind::Thought,
                Message::upsert(thought.message_id, thought.content),
            ),
            other => return self.report(other, observed_at, sighting, output),
        };
        self.message(kind, message, observed_at, output);
    }

    /// Folds an update other than an agent message.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
    )]
    fn report(
        &mut self,
        update: SessionUpdate,
        observed_at: i64,
        sighting: Sighting,
        output: &mut Vec<Output>,
    ) {
        match update {
            SessionUpdate::ToolCallUpdate(update) => {
                let report = ToolReport {
                    id: update.tool_call_id.0.to_string(),
                    fields: update.into(),
                    observed_at,
                    sighting,
                };
                self.tool_update(report, output);
            }
            SessionUpdate::ToolCallContentChunk(chunk) => {
                let report = ToolReport {
                    id: chunk.tool_call_id.0.to_string(),
                    fields: ToolFields::appended(chunk.content),
                    observed_at,
                    sighting,
                };
                self.tool_update(report, output);
            }
            SessionUpdate::PlanUpdate(update) => {
                self.plan_update(update, observed_at, output);
            }
            SessionUpdate::PlanRemoved(removed) => {
                self.plan(
                    Plan {
                        id: Some(removed.plan_id.0.to_string()),
                        at: Some(observed_at),
                        content: PlanContent::Removed,
                    },
                    output,
                );
            }
            SessionUpdate::UsageUpdate(usage) => {
                self.latest_usage = Some(usage.used);
            }
            SessionUpdate::CompactionUpdate(update) => {
                self.compaction_update(update, observed_at, output);
            }
            SessionUpdate::CompactionSummaryChunk(chunk) => {
                self.summary_chunk(chunk, observed_at, output);
            }
            SessionUpdate::SessionMessage(message) => {
                self.session_message(message, output);
            }
            SessionUpdate::SessionMessageChunk(chunk) => {
                self.session_message_chunk(chunk, output);
            }
            // ACP may add notification kinds this fold does not own.
            _ => {}
        }
    }

    /// Applies a report to a call of this turn, starts a call at its first
    /// report, or stores the report as a patch for a call an earlier turn
    /// reported.
    fn tool_update(&mut self, report: ToolReport, output: &mut Vec<Output>) {
        let ToolReport {
            id,
            fields,
            observed_at,
            sighting,
        } = report;
        if self.tools.iter().any(|pending| pending.body.id == id) {
            self.report_tool(id, fields, observed_at, output);
            return;
        }
        if sighting == Sighting::New {
            self.patched_tools.remove(&id);
            self.report_tool(id, fields, observed_at, output);
            return;
        }
        self.track_patch(&id, fields.status(), output);
        self.flush_pending(output);
        let order = self.next_order;
        self.next_order += 1;
        let patch = ToolPatch {
            id,
            patch_id: EntryId::new(),
            key: format!("{}:{order}", self.turn),
            order,
            fields,
            observed_at,
        };
        output.push(Output::ToolPatch(Box::new(patch)));
    }

    fn track_patch(&mut self, id: &str, status: Option<&AcpStatus>, output: &mut Vec<Output>) {
        if matches!(status, Some(AcpStatus::Pending | AcpStatus::InProgress)) {
            if self.patched_tools.insert(id.to_owned()) {
                self.tool_boundary(output);
            }
            return;
        }
        if matches!(status, Some(AcpStatus::Completed | AcpStatus::Failed)) {
            self.patched_tools.remove(id);
        }
    }

    fn plan_update(&mut self, update: PlanUpdate, observed_at: i64, output: &mut Vec<Output>) {
        let (id, content) = match update.plan {
            PlanUpdateContent::Items(plan) => (plan.plan_id, plan_items(plan.entries)),
            PlanUpdateContent::Markdown(plan) => (
                plan.plan_id,
                PlanContent::Markdown {
                    text: plan.content,
                    path: plan
                        .path
                        .map(|path| path.into_inner().to_string_lossy().into_owned()),
                },
            ),
            PlanUpdateContent::Other(_) | _ => return,
        };
        self.plan(
            Plan {
                id: Some(id.0.to_string()),
                at: Some(observed_at),
                content,
            },
            output,
        );
    }

    fn summary_chunk(
        &mut self,
        chunk: CompactionSummaryChunk,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) {
        let id = chunk.compaction_id.0.to_string();
        if self.finished_compactions.contains(&id) {
            return;
        }
        let index = self.compaction_index(id, observed_at, output);
        self.compactions[index]
            .body
            .summary
            .push_str(&text_of(vec![chunk.content]));
        output.push(self.compactions[index].output());
    }

    fn compaction_update(
        &mut self,
        update: CompactionUpdate,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) {
        let MaybeUndefined::Value(status) = &update.status else {
            return;
        };
        let Some(status) = compaction_status(status) else {
            return;
        };
        let id = update.compaction_id.0.to_string();
        if self.finished_compactions.contains(&id) {
            return;
        }
        let (meta_before, meta_after) = compaction_meta(update.meta);
        let latest_usage = self.latest_usage;
        let index = self.compaction_index(id, observed_at, output);
        let compaction = &mut self.compactions[index].body;
        compaction.status = status;
        apply_compaction_tokens(compaction, meta_before, meta_after, latest_usage);
        apply_compaction_text(compaction, update.summary, update.error);
        if status == CompactionStatus::InProgress {
            output.push(self.compactions[index].output());
        } else {
            self.commit_compaction(index, output);
        }
    }

    /// The index of the compaction with this id, started when first seen.
    fn compaction_index(
        &mut self,
        id: String,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) -> usize {
        let latest_usage = self.latest_usage;
        let index = if let Some(index) = self
            .compactions
            .iter()
            .position(|pending| pending.body.id == id)
        {
            index
        } else {
            let pending = self.next_pending(
                output,
                Compaction {
                    id,
                    status: CompactionStatus::InProgress,
                    summary: String::new(),
                    // The harness cannot know the thread's entries; the
                    // server records which its turn covered.
                    covered_through: None,
                    error: None,
                    tokens_before: latest_usage,
                    tokens_after: None,
                    started_at: observed_at,
                    ended_at: observed_at,
                },
            );
            self.compactions.push(pending);
            self.compactions.len() - 1
        };
        self.compactions[index].body.ended_at = observed_at;
        index
    }

    fn commit_compaction(&mut self, index: usize, output: &mut Vec<Output>) {
        self.flush_pending(output);
        let pending = self.compactions.remove(index);
        self.finished_compactions.insert(pending.body.id.clone());
        output.push(pending.into_output());
    }

    fn session_message(&mut self, message: SessionMessage, output: &mut Vec<Output>) {
        self.commit_text(output);
        let id = message.message_id.0.to_string();
        let index = self.session_message_index(id, output);
        let record = &mut self.session_messages[index].body;
        patch_session_id(&mut record.sender_session_id, message.sender_session_id);
        patch_session_id(
            &mut record.recipient_session_id,
            message.recipient_session_id,
        );
        match message.content {
            MaybeUndefined::Value(blocks) if blocks.is_empty() => record.text.clear(),
            MaybeUndefined::Value(blocks) => record.text = text_of(blocks),
            MaybeUndefined::Null => record.text.clear(),
            MaybeUndefined::Undefined => {}
        }
    }

    fn session_message_chunk(&mut self, chunk: SessionMessageChunk, output: &mut Vec<Output>) {
        self.commit_text(output);
        let id = chunk.message_id.0.to_string();
        let index = self.session_message_index(id, output);
        let piece = text_of(vec![chunk.content]);
        self.session_messages[index].body.text.push_str(&piece);
    }

    fn session_message_index(&mut self, id: String, output: &mut Vec<Output>) -> usize {
        if let Some(index) = self
            .session_messages
            .iter()
            .position(|pending| pending.body.id == id)
        {
            return index;
        }
        let record =
            self.committed_session_messages
                .get(&id)
                .cloned()
                .unwrap_or(SessionMessageRecord {
                    id,
                    sender_session_id: None,
                    recipient_session_id: None,
                    text: String::new(),
                });
        let pending = self.next_pending(output, record);
        self.session_messages.push(pending);
        self.session_messages.len() - 1
    }

    fn commit_session_messages(&mut self, output: &mut Vec<Output>) {
        for pending in self.session_messages.drain(..) {
            self.committed_session_messages
                .insert(pending.body.id.clone(), pending.body.clone());
            output.push(pending.into_output());
        }
    }

    /// The uncommitted entries in start order. Compactions are committed at
    /// start, so they are not part of the live overlay.
    #[must_use]
    pub fn live(&self) -> LiveTurn {
        let mut entries: Vec<_> = self
            .tools
            .iter()
            .filter(|pending| !pending.body.status.is_settled())
            .map(Pending::entry)
            .chain(self.session_messages.iter().map(Pending::entry))
            .chain(self.text.iter().map(Pending::entry))
            .collect();
        entries.sort_unstable_by_key(|entry| entry.order);
        LiveTurn {
            turn: self.turn.clone(),
            entries,
        }
    }

    /// Whether this turn is still waiting for any known call to settle.
    #[must_use]
    pub fn has_open_tools(&self) -> bool {
        self.tools
            .iter()
            .any(|pending| !pending.body.status.is_settled())
            || !self.patched_tools.is_empty()
    }

    /// Commits current prose and unfinished tools as they stand.
    pub fn finish(&mut self) -> Vec<Output> {
        self.patched_tools.clear();
        let mut output = Vec::new();
        self.flush_pending(&mut output);
        output.extend(
            self.tools
                .drain(..)
                .filter(|pending| !pending.body.status.is_settled())
                .map(Pending::into_output),
        );
        output.extend(self.compactions.drain(..).map(Pending::into_output));
        output
    }

    /// The current streamed prose segment, committed under its stable id on
    /// every publish.
    #[must_use]
    pub fn checkpoint(&self) -> Option<Output> {
        let pending = self.text.as_ref()?;
        (pending.body.kind == TextKind::Text).then(|| pending.output())
    }

    /// Commits every earlier uncommitted item before a new entry id is
    /// minted, keeping entry ids and commit order monotonic.
    fn flush_pending(&mut self, output: &mut Vec<Output>) {
        self.commit_text(output);
        self.commit_session_messages(output);
    }

    fn next_output(&mut self, output: &mut Vec<Output>, body: Body) -> Output {
        self.flush_pending(output);
        let order = self.next_order;
        self.next_order += 1;
        Output::Entry {
            id: EntryId::new(),
            entry: Box::new(Entry {
                key: format!("{}:{order}", self.turn),
                order,
                body,
            }),
        }
    }

    fn next_pending<T>(&mut self, output: &mut Vec<Output>, body: T) -> Pending<T> {
        self.flush_pending(output);
        let order = self.next_order;
        self.next_order += 1;
        Pending {
            id: EntryId::new(),
            key: format!("{}:{order}", self.turn),
            order,
            body,
        }
    }

    /// Folds a message chunk, or the new text of a whole-message report.
    fn message(
        &mut self,
        kind: TextKind,
        message: Message,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) {
        let same_id = self
            .streaming
            .as_ref()
            .is_some_and(|(id, _)| *id == message.id);
        let blocks = match message.content {
            MessageContent::Chunk(block) => vec![*block],
            MessageContent::Whole(blocks) => {
                let text = text_of(blocks.clone());
                let streamed = self
                    .streaming
                    .as_ref()
                    .filter(|_| same_id)
                    .map_or("", |(_, streamed)| streamed.as_str());
                match text.strip_prefix(streamed) {
                    // Text the chunks already delivered, or a revision of it
                    // the transcript cannot take back.
                    Some("") | None if same_id => return,
                    Some(added) if same_id => vec![ContentBlock::from(added.to_owned())],
                    Some(_) | None => blocks,
                }
            }
        };
        if !same_id {
            self.streaming = Some((message.id, String::new()));
            // A new message starts new segments, even of the same kind.
            self.commit_text(output);
            self.message = None;
        }
        for block in blocks {
            if let (ContentBlock::Text(text), Some((_, streamed))) = (&block, &mut self.streaming) {
                streamed.push_str(&text.text);
            }
            self.chunk(kind, block, observed_at, output);
        }
    }

    fn chunk(
        &mut self,
        kind: TextKind,
        content: ContentBlock,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) {
        self.commit_session_messages(output);
        let same_message = self
            .message
            .as_ref()
            .is_some_and(|(active, _)| *active == kind);
        if !same_message {
            self.commit_text(output);
            self.message = None;
        }
        let ContentBlock::Text(content) = content else {
            let media = self.next_output(
                output,
                Body::Media(Box::new(Media {
                    block: block(content),
                    blob: None,
                    source: kind,
                    at: observed_at,
                })),
            );
            output.push(media);
            return;
        };
        if kind == TextKind::Text {
            if !same_message && !self.answer.is_empty() {
                self.prior_prose = std::mem::take(&mut self.answer);
            }
            self.answer.push_str(&content.text);
        }
        self.append_text(kind, &content.text, observed_at, output);
    }

    fn append_text(
        &mut self,
        kind: TextKind,
        text: &str,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) {
        let mut current = self.text.take();
        let mut remaining = text;
        while !remaining.is_empty() {
            let pending =
                current.get_or_insert_with(|| self.new_segment(kind, observed_at, output));
            let segment = &mut pending.body.segment;
            let room = TEXT_RUN.saturating_sub(segment.text.len()).max(1);
            let split = text_split(remaining, room);
            let (head, tail) = remaining.split_at(split);
            segment.text.push_str(head);
            segment.ended_at = Some(observed_at);
            remaining = tail;
            let full = segment.text.len() >= TEXT_RUN;
            if full && let Some(committed) = current.take() {
                output.push(committed.into_output());
            }
        }
        self.text = current;
    }

    fn new_segment(
        &mut self,
        kind: TextKind,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) -> Pending<TextSegment> {
        let mut pending = self.next_pending(
            output,
            TextSegment {
                kind,
                segment: Segment {
                    text: String::new(),
                    message: String::new(),
                    started_at: Some(observed_at),
                    ended_at: Some(observed_at),
                },
            },
        );
        let message = self
            .message
            .get_or_insert_with(|| (kind, pending.key.clone()));
        pending.body.segment.message.clone_from(&message.1);
        pending
    }

    fn tool_boundary(&mut self, output: &mut Vec<Output>) {
        self.flush_pending(output);
        self.message = None;
        self.streaming = None;
        if !self.answer.is_empty() {
            self.prior_prose = std::mem::take(&mut self.answer);
        }
    }

    fn report_tool(
        &mut self,
        id: String,
        fields: ToolFields,
        observed_at: i64,
        output: &mut Vec<Output>,
    ) {
        let index = if let Some(index) = self.tools.iter().position(|pending| pending.body.id == id)
        {
            index
        } else {
            self.tool_boundary(output);
            let pending = self.next_pending(output, ToolCall::new(id));
            self.tools.push(pending);
            self.tools.len() - 1
        };
        ToolPatch::report(&mut self.tools[index].body, fields, observed_at);
        if self.tools[index].body.status.is_settled() {
            self.flush_pending(output);
        }
        output.push(self.tools[index].output());
    }

    fn plan(&mut self, plan: Plan, output: &mut Vec<Output>) {
        let output_entry = self.next_output(output, Body::Plan(plan));
        output.push(output_entry);
    }

    fn commit_text(&mut self, output: &mut Vec<Output>) {
        output.extend(self.text.take().map(Pending::into_output));
    }
}

fn text_split(remaining: &str, room: usize) -> usize {
    if remaining.len() <= room {
        return remaining.len();
    }
    let boundary = remaining.floor_char_boundary(room);
    if boundary == 0 {
        remaining
            .chars()
            .next()
            .map_or(remaining.len(), char::len_utf8)
    } else {
        boundary
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
)]
const fn compaction_status(status: &AcpCompaction) -> Option<CompactionStatus> {
    match status {
        AcpCompaction::InProgress => Some(CompactionStatus::InProgress),
        AcpCompaction::Completed => Some(CompactionStatus::Completed),
        AcpCompaction::Failed => Some(CompactionStatus::Failed),
        AcpCompaction::Cancelled => Some(CompactionStatus::Cancelled),
        // Future ACP compaction states are not part of viz's protocol.
        _ => None,
    }
}

fn compaction_meta(meta: MaybeUndefined<crate::schema::Meta>) -> (Option<u64>, Option<u64>) {
    let MaybeUndefined::Value(meta) = meta else {
        return (None, None);
    };
    (
        meta_u64(
            &meta,
            &["tokensBefore", "tokens_before", "preTokens", "pre_tokens"],
        ),
        meta_u64(
            &meta,
            &["tokensAfter", "tokens_after", "postTokens", "post_tokens"],
        ),
    )
}

fn apply_compaction_tokens(
    compaction: &mut Compaction,
    before: Option<u64>,
    after: Option<u64>,
    latest_usage: Option<u64>,
) {
    if let Some(before) = before {
        compaction.tokens_before = Some(before);
    }
    if let Some(after) = after {
        compaction.tokens_after = Some(after);
        return;
    }
    if compaction.status == CompactionStatus::Completed
        && compaction.tokens_after.is_none()
        && let (Some(before), Some(now)) = (compaction.tokens_before, latest_usage)
        && now < before
    {
        compaction.tokens_after = Some(now);
    }
}

fn apply_compaction_text(
    compaction: &mut Compaction,
    summary: MaybeUndefined<Vec<ContentBlock>>,
    error: MaybeUndefined<String>,
) {
    match summary {
        MaybeUndefined::Value(blocks) => compaction.summary = text_of(blocks),
        MaybeUndefined::Null => compaction.summary.clear(),
        MaybeUndefined::Undefined => {}
    }
    match error {
        MaybeUndefined::Value(error) => compaction.error = Some(error),
        MaybeUndefined::Null => compaction.error = None,
        MaybeUndefined::Undefined => {}
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
)]
fn text_of(blocks: Vec<ContentBlock>) -> String {
    blocks
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text),
            // Only text contributes to a summary or instruction.
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "ACP enums are non-exhaustive; known ignored variants share the future-variant fallback"
)]
fn plan_items(entries: Vec<crate::schema::PlanEntry>) -> PlanContent {
    let entries = entries
        .into_iter()
        .map(|entry| PlanEntry {
            content: entry.content,
            priority: match entry.priority {
                PlanEntryPriority::High => PlanPriority::High,
                PlanEntryPriority::Low => PlanPriority::Low,
                _ => PlanPriority::Medium,
            },
            status: match entry.status {
                PlanEntryStatus::InProgress => PlanStatus::InProgress,
                PlanEntryStatus::Completed => PlanStatus::Completed,
                _ => PlanStatus::Pending,
            },
        })
        .collect();
    PlanContent::Items { entries }
}

fn patch_session_id(target: &mut Option<String>, update: MaybeUndefined<SessionId>) {
    match update {
        MaybeUndefined::Value(session_id) => *target = Some(session_id.0.to_string()),
        MaybeUndefined::Null => *target = None,
        MaybeUndefined::Undefined => {}
    }
}

fn meta_u64(meta: &crate::schema::Meta, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| meta.get(*key).and_then(serde_json::Value::as_u64))
}
