//! Transcript entries, tool patches, turn-aligned anchored pagination, and the
//! full-text search index.

use std::collections::HashMap;

use toasty::{Embed, Executor, Model};
use viz_protocol::{Body, EntryAnchor, ToolCall, TranscriptEntry, limits};

use super::{
    entry_wire::{bound_tool_content, preview, serialized_len, shorten},
    from_json,
    threads::StoredThread,
};
use crate::{
    acp::Output,
    error::Error,
    wire::{Entry, EntryId, EntryPage, NewEntry, SearchHit, ThreadId, ToolCallStatus},
};

#[derive(Debug, Clone, Copy, Embed)]
#[column(type = text)]
pub(in crate::workspace) enum StoredEntryKind {
    Prompt,
    Transcript,
    ToolUpdate,
    Run,
    Continued,
    Resumed,
    TaskResult,
}

#[derive(Debug, Model)]
#[table = "entries"]
pub(in crate::workspace) struct StoredEntry {
    #[key]
    #[auto]
    seq: i64,
    #[unique]
    id: Vec<u8>,
    thread: Vec<u8>,
    tool_session: Option<String>,
    data: String,
    rev: i64,
    pub(super) kind: StoredEntryKind,
    tool_call: Option<String>,
    payload_blob: Option<String>,
    payload_bytes: Option<i64>,
}

/// The FTS5 virtual table is created by the workspace migrations.
#[derive(Debug, Model)]
#[table = "search_entries"]
pub(in crate::workspace) struct SearchEntry {
    #[key]
    #[column("rowid")]
    seq: i64,
    text: String,
}

impl From<&NewEntry> for StoredEntryKind {
    fn from(data: &NewEntry) -> Self {
        match data {
            NewEntry::Prompt { .. } => Self::Prompt,
            NewEntry::Transcript(_) => Self::Transcript,
            NewEntry::ToolUpdate { .. } => Self::ToolUpdate,
            NewEntry::Run(_) => Self::Run,
            NewEntry::Continued => Self::Continued,
            NewEntry::Resumed => Self::Resumed,
            NewEntry::TaskResult { .. } => Self::TaskResult,
        }
    }
}

/// Holds the blob lease until the transaction that publishes its reference
/// returns.
pub(in crate::workspace) struct PreparedEntry {
    data: String,
    blob: Option<(String, u64, super::super::reconcile::BlobPermit)>,
}

impl PreparedEntry {
    pub(in crate::workspace) fn blob_id(&self) -> Option<&str> {
        self.blob.as_ref().map(|(id, _, _)| id.as_str())
    }

    pub(in crate::workspace) fn inline(data: &NewEntry) -> Result<Self, Error> {
        Ok(Self {
            data: serde_json::to_string(data)?,
            blob: None,
        })
    }

    pub(in crate::workspace) async fn stage(
        blobs: &super::super::blobs::BlobStore,
        data: &NewEntry,
    ) -> Result<Self, Error> {
        let full = serde_json::to_string(data)?;
        if full.len() <= limits::ENTRY_WIRE_BUDGET {
            return Ok(Self {
                data: full,
                blob: None,
            });
        }
        let mut projected = data.clone();
        shorten(&mut projected, true);
        bound_tool_content(&mut projected);
        Ok(Self {
            data: serde_json::to_string(&projected)?,
            blob: Some(blobs.put(full.into_bytes()).await?),
        })
    }
}

pub(in crate::workspace) async fn append_entry(
    db: &mut dyn Executor,
    thread: ThreadId,
    data: &NewEntry,
    prepared: &PreparedEntry,
) -> Result<EntryId, Error> {
    append_prepared(db, thread, EntryId::new(), data, prepared).await
}

pub(in crate::workspace) async fn append_prepared(
    db: &mut dyn Executor,
    thread: ThreadId,
    id: EntryId,
    data: &NewEntry,
    prepared: &PreparedEntry,
) -> Result<EntryId, Error> {
    let entry = insert(db, thread, id, data, prepared, None).await?;
    if let Some(text) = indexed_text(data) {
        index(db, entry.seq, text).await?;
    }
    Ok(id)
}

impl PreparedEntry {
    async fn record_blob(
        &self,
        db: &mut dyn Executor,
    ) -> Result<(Option<String>, Option<i64>), Error> {
        let Some((blob, size, _lease)) = &self.blob else {
            return Ok((None, None));
        };
        super::super::attachments::record_blob(
            db,
            blob.clone(),
            *size,
            "application/json".to_owned(),
            super::now(),
        )
        .await?;
        Ok((
            Some(blob.clone()),
            Some(i64::try_from(*size).map_err(Error::corrupt)?),
        ))
    }
}

pub(super) async fn insert(
    db: &mut dyn Executor,
    thread: ThreadId,
    id: EntryId,
    data: &NewEntry,
    prepared: &PreparedEntry,
    session: Option<&str>,
) -> Result<StoredEntry, Error> {
    let (blob, size) = prepared.record_blob(db).await?;
    let tool = match data {
        NewEntry::Transcript(TranscriptEntry {
            body: Body::Tool(call),
            ..
        }) => Some(call.id.clone()),
        _ => None,
    };
    Ok(StoredEntry::create()
        .id(id.as_uuid().as_bytes().to_vec())
        .thread(thread.as_uuid().as_bytes().to_vec())
        .data(prepared.data.as_str())
        .rev(0)
        .kind(StoredEntryKind::from(data))
        .tool_session(session.filter(|_| tool.is_some()).map(str::to_owned))
        .tool_call(tool)
        .payload_blob(blob)
        .payload_bytes(size)
        .exec(db)
        .await?)
}

pub(super) struct EntryPayload {
    pub(super) data: String,
    pub(super) blob: Option<String>,
    pub(super) size: Option<u64>,
    pub(super) rev: u64,
}

pub(super) async fn entry_payload(
    db: &mut dyn Executor,
    thread: ThreadId,
    entry: EntryId,
) -> Result<EntryPayload, Error> {
    let fields = StoredEntry::fields();
    let (data, blob, size, rev) = StoredEntry::filter_by_id(entry.as_uuid().as_bytes().to_vec())
        .filter(fields.thread().eq(thread.as_uuid().as_bytes().to_vec()))
        .select((
            fields.data(),
            fields.payload_blob(),
            fields.payload_bytes(),
            fields.rev(),
        ))
        .first()
        .exec(db)
        .await?
        .ok_or_else(|| Error::not_found(format!("no entry {entry} in thread {thread}")))?;
    Ok(EntryPayload {
        data,
        blob,
        size: size
            .map(u64::try_from)
            .transpose()
            .map_err(Error::corrupt)?,
        rev: u64::try_from(rev).map_err(Error::corrupt)?,
    })
}

type ToolPatch = (String, ToolCallStatus);

pub(in crate::workspace) struct Publication {
    entry: Option<PublicationEntry>,
    revision: Option<(EntryId, PreparedEntry, Option<String>)>,
    patch: Option<ToolPatch>,
}

struct PublicationEntry {
    id: EntryId,
    data: NewEntry,
    prepared: PreparedEntry,
}

#[derive(Default)]
pub(in crate::workspace) struct Publisher {
    tools: HashMap<String, (EntryId, TranscriptEntry)>,
}

impl Publisher {
    /// The writer queue serializes the lookup and staging with the later
    /// transaction. Repeated patches in a batch see earlier staged revisions.
    pub(in crate::workspace) async fn prepare(
        &mut self,
        db: &mut dyn Executor,
        blobs: &super::super::blobs::BlobStore,
        thread: Option<ThreadId>,
        session: &str,
        output: Output,
    ) -> Result<Publication, Error> {
        let mut revision = None;
        let mut patch = None;
        let id = EntryId::new();
        let data = match output {
            Output::Entry(entry) => NewEntry::Transcript(*entry),
            Output::ToolPatch(report) => {
                if let (Some(thread), false) = (thread, self.tools.contains_key(&report.id)) {
                    let fields = StoredEntry::fields();
                    if let Some(previous) = thread_entries(thread)
                        .filter(fields.tool_session().eq(Some(session.to_owned())))
                        .filter(fields.tool_call().eq(Some(report.id.clone())))
                        .order_by(fields.id().desc())
                        .first()
                        .exec(db)
                        .await?
                        && let NewEntry::Transcript(entry) = previous.read_data(blobs).await?
                        && matches!(entry.body, Body::Tool(_))
                    {
                        self.tools
                            .insert(report.id.clone(), (entry_id(&previous.id)?, entry));
                    }
                }
                if let Some((prior, original)) = self.tools.get_mut(&report.id)
                    && let Body::Tool(record) = &mut original.body
                {
                    let updated = report.apply((**record).clone());
                    patch = Some((updated.id.clone(), updated.status));
                    if updated == **record {
                        return Ok(Publication {
                            entry: None,
                            revision: None,
                            patch,
                        });
                    }
                    let title = (updated.title != record.title).then(|| updated.title.clone());
                    **record = updated.clone();
                    let prepared =
                        PreparedEntry::stage(blobs, &NewEntry::Transcript(original.clone()))
                            .await?;
                    revision = Some((*prior, prepared, title));
                    NewEntry::ToolUpdate {
                        entry: *prior,
                        record: Box::new(updated),
                    }
                } else {
                    let key = report.key.clone();
                    let order = report.order;
                    let call = ToolCall::new(report.id.clone());
                    let record = report.apply(call);
                    patch = Some((record.id.clone(), record.status));
                    NewEntry::Transcript(TranscriptEntry {
                        key,
                        order,
                        body: Body::Tool(Box::new(record)),
                    })
                }
            }
        };
        if let NewEntry::Transcript(entry) = &data
            && let Body::Tool(call) = &entry.body
        {
            self.tools.insert(call.id.clone(), (id, entry.clone()));
        }
        let prepared = match PreparedEntry::stage(blobs, &data).await {
            Ok(prepared) => prepared,
            Err(error) => {
                let blob = revision
                    .as_ref()
                    .and_then(|(_, prepared, _)| prepared.blob_id());
                super::super::attachments::release_unadopted(db, blob.as_slice()).await;
                return Err(error);
            }
        };
        Ok(Publication {
            entry: Some(PublicationEntry { id, data, prepared }),
            revision,
            patch,
        })
    }
}

impl Publication {
    pub(in crate::workspace) fn blob_ids(&self) -> [Option<&str>; 2] {
        [
            self.entry
                .as_ref()
                .and_then(|entry| entry.prepared.blob_id()),
            self.revision
                .as_ref()
                .and_then(|(_, prepared, _)| prepared.blob_id()),
        ]
    }

    pub(in crate::workspace) async fn publish(
        &self,
        db: &mut dyn Executor,
        thread: ThreadId,
        session: &str,
    ) -> Result<Option<ToolPatch>, Error> {
        if let Some((id, prepared, title)) = &self.revision {
            let mut row = StoredEntry::filter_by_id(id.as_uuid().as_bytes().to_vec())
                .first()
                .exec(db)
                .await?
                .ok_or_else(|| Error::corrupt("missing tool entry"))?;
            let (blob, bytes) = prepared.record_blob(db).await?;
            let rev = row.rev + 1;
            row.update()
                .data(prepared.data.as_str())
                .payload_blob(blob)
                .payload_bytes(bytes)
                .rev(rev)
                .exec(db)
                .await?;
            if let Some(title) = title {
                SearchEntry::delete_by_seq(db, row.seq).await?;
                index(db, row.seq, title).await?;
            }
        }
        if let Some(entry) = &self.entry {
            let row = insert(
                db,
                thread,
                entry.id,
                &entry.data,
                &entry.prepared,
                Some(session),
            )
            .await?;
            if let Some(text) = indexed_text(&entry.data) {
                index(db, row.seq, text).await?;
            }
        }
        Ok(self.patch.clone())
    }
}

fn indexed_text(data: &NewEntry) -> Option<&str> {
    Some(match data {
        NewEntry::Prompt { prompt, .. } => &prompt.text,
        NewEntry::TaskResult { text, .. } => text,
        NewEntry::Transcript(entry) => match &entry.body {
            Body::Text(segment) | Body::Thought(segment) => &segment.text,
            Body::Tool(tool) => &tool.title,
            Body::Compaction(compaction) => &compaction.summary,
            Body::Plan(_) | Body::Media(_) => return None,
        },
        _ => return None,
    })
}

/// Indexes an entry's text under the entry's rowid, which search joins back
/// to `entries`.
async fn index(db: &mut dyn Executor, rowid: i64, text: &str) -> Result<(), Error> {
    if !text.trim().is_empty() {
        SearchEntry::create()
            .seq(rowid)
            .text(text.replace(['\0', '\u{1}', '\u{2}'], " "))
            .exec(db)
            .await?;
    }
    Ok(())
}

pub(in crate::workspace) async fn latest_entry_id(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<Option<EntryId>, Error> {
    let fields = StoredEntry::fields();
    thread_entries(thread)
        .order_by(fields.id().desc())
        .select(fields.id())
        .first()
        .exec(db)
        .await?
        .map(|id| entry_id(&id))
        .transpose()
}

/// Reads a single stored entry without wire projection trimming (used by MCP
/// `thread_read` whole-entry inspection).
pub(in crate::workspace) async fn read_entry_raw(
    workspace: &super::super::Workspace,
    thread: ThreadId,
    entry: EntryId,
) -> Result<Entry, Error> {
    let _files = workspace.leases.read_blob_files().await;
    let stored = workspace
        .db
        .orm_read(move |db| Box::pin(async move { entry_payload(db, thread, entry).await }))
        .await?;
    let data = match (stored.blob, stored.size) {
        (Some(blob), Some(size)) => {
            let bytes =
                workspace.blobs.read(&blob, size).await.map_err(|error| {
                    Error::unavailable(format!("reading entry payload: {error}"))
                })?;
            serde_json::from_slice(&bytes).map_err(Error::corrupt)?
        }
        (None, None) => from_json(&stored.data)?,
        _ => return Err(Error::corrupt("incomplete transcript payload reference")),
    };
    Ok(Entry {
        id: entry,
        full: None,
        data,
    })
}

/// Reads an anchored, turn-aligned page of projected entries bounded safely
/// below [`limits::MAX_WS_FRAME`].
pub(in crate::workspace) async fn entries(
    db: &mut dyn Executor,
    thread: ThreadId,
    anchor: EntryAnchor,
    limit: usize,
    byte_budget: usize,
) -> Result<EntryPage, Error> {
    let budget = byte_budget.min(limits::PAGE_WIRE_BYTES);
    if StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
        .count()
        .exec(db)
        .await?
        == 0
    {
        return Err(Error::NoThread(thread));
    }
    match anchor {
        EntryAnchor::Latest => page_backward(db, thread, None, limit, budget).await,
        EntryAnchor::Before { entry } => {
            page_backward(db, thread, Some(entry), limit, budget).await
        }
        EntryAnchor::After { entry } => page_forward(db, thread, entry, limit, budget).await,
        EntryAnchor::Around { entry } => page_around(db, thread, entry, limit, budget).await,
    }
}

async fn page_backward(
    db: &mut dyn Executor,
    thread: ThreadId,
    before: Option<EntryId>,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let fields = StoredEntry::fields();
    let mut query = visible_entries(thread);
    if let Some(before) = before {
        query = query.filter(fields.id().lt(before.as_uuid().as_bytes().to_vec()));
    }
    let fetched = sized_entries(db, query.order_by(fields.id().desc()).limit(limit + 1)).await?;

    let mut entries = Vec::with_capacity(fetched.len().min(limit));
    let mut bytes = 0usize;
    let mut has_older = fetched.len() > limit;
    for (mut entry, stored_bytes) in fetched.into_iter().take(limit) {
        let size = projected_size(&mut entry, stored_bytes);
        let needed = size.saturating_add(usize::from(!entries.is_empty()));
        if !entries.is_empty() && bytes.saturating_add(needed) > budget {
            has_older = true;
            break;
        }
        bytes = bytes.saturating_add(needed);
        entries.push(entry);
    }

    if has_older
        && entries.last().is_some_and(|oldest| !is_turn_start(oldest))
        && let Some(cut) = entries.iter().rposition(is_turn_start)
    {
        entries.truncate(cut + 1);
    }

    entries.reverse();
    let older_cursor = if has_older {
        entries.first().map(|entry| entry.id)
    } else {
        None
    };
    let newer_cursor = if before.is_some()
        && let Some(last) = entries.last()
        && has_visible_after(db, thread, last.id).await?
    {
        Some(last.id)
    } else {
        None
    };
    Ok(EntryPage {
        entries,
        before: older_cursor,
        after: newer_cursor,
    })
}

async fn page_forward(
    db: &mut dyn Executor,
    thread: ThreadId,
    after: EntryId,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let fields = StoredEntry::fields();
    let query = visible_entries(thread).filter(fields.id().gt(after.as_uuid().as_bytes().to_vec()));
    let fetched = sized_entries(db, query.order_by(fields.id().asc()).limit(limit + 1)).await?;

    let mut entries = Vec::with_capacity(fetched.len().min(limit));
    let mut bytes = 0usize;
    let mut has_newer = fetched.len() > limit;
    for (mut entry, stored_bytes) in fetched.into_iter().take(limit) {
        let size = projected_size(&mut entry, stored_bytes);
        let needed = size.saturating_add(usize::from(!entries.is_empty()));
        if !entries.is_empty() && bytes.saturating_add(needed) > budget {
            has_newer = true;
            break;
        }
        bytes = bytes.saturating_add(needed);
        entries.push(entry);
    }

    let older_cursor = if let Some(first) = entries.first()
        && has_visible_before(db, thread, first.id).await?
    {
        Some(first.id)
    } else {
        None
    };
    let newer_cursor = if has_newer {
        entries.last().map(|entry| entry.id)
    } else {
        None
    };
    Ok(EntryPage {
        entries,
        before: older_cursor,
        after: newer_cursor,
    })
}

async fn page_around(
    db: &mut dyn Executor,
    thread: ThreadId,
    target: EntryId,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let fields = StoredEntry::fields();
    let target_key = target.as_uuid().as_bytes().to_vec();
    let turn_start = thread_entries(thread)
        .filter(
            fields.id().le(target_key.clone()).and(
                fields
                    .kind()
                    .in_list([StoredEntryKind::Prompt, StoredEntryKind::Continued]),
            ),
        )
        .order_by(fields.id().desc())
        .select(fields.id())
        .first()
        .exec(db)
        .await?
        .map(|key| entry_id(&key))
        .transpose()?;
    let half_limit = limit / 2;
    let half_budget = (budget / 2).max(limits::ENTRY_WIRE_BUDGET);
    let back_fetched = sized_entries(
        db,
        visible_entries(thread)
            .filter(fields.id().lt(target_key.clone()))
            .order_by(fields.id().desc())
            .limit(half_limit + 1),
    )
    .await?;

    let mut back = Vec::with_capacity(back_fetched.len().min(half_limit));
    let mut back_bytes = 0usize;
    let mut has_older = back_fetched.len() > half_limit;
    for (mut entry, stored_bytes) in back_fetched.into_iter().take(half_limit) {
        let size = projected_size(&mut entry, stored_bytes);
        let needed = size.saturating_add(usize::from(!back.is_empty()));
        let must_include_turn = turn_start.is_some_and(|start| entry.id >= start);
        if !back.is_empty() && !must_include_turn && back_bytes.saturating_add(needed) > half_budget
        {
            has_older = true;
            break;
        }
        if back_bytes.saturating_add(needed) > budget {
            has_older = true;
            break;
        }
        back_bytes = back_bytes.saturating_add(needed);
        back.push(entry);
    }
    if has_older
        && back.last().is_some_and(|oldest| !is_turn_start(oldest))
        && let Some(cut) = back.iter().rposition(is_turn_start)
    {
        back.truncate(cut + 1);
    }
    back.reverse();

    let fwd_limit = limit - back.len();
    let fwd_budget = budget.saturating_sub(back_bytes);
    let fwd_fetched = sized_entries(
        db,
        visible_entries(thread)
            .filter(fields.id().ge(target_key))
            .order_by(fields.id().asc())
            .limit(fwd_limit + 1),
    )
    .await?;

    let mut forward = Vec::with_capacity(fwd_fetched.len().min(fwd_limit));
    let mut fwd_bytes = 0usize;
    let mut has_newer = fwd_fetched.len() > fwd_limit;
    for (mut entry, stored_bytes) in fwd_fetched.into_iter().take(fwd_limit) {
        let size = projected_size(&mut entry, stored_bytes);
        let needed = size.saturating_add(usize::from(!forward.is_empty() || !back.is_empty()));
        if !forward.is_empty() && fwd_bytes.saturating_add(needed) > fwd_budget {
            has_newer = true;
            break;
        }
        fwd_bytes = fwd_bytes.saturating_add(needed);
        forward.push(entry);
    }

    back.extend(forward);
    let older_cursor = if let Some(first) = back.first()
        && (has_older || has_visible_before(db, thread, first.id).await?)
    {
        Some(first.id)
    } else {
        None
    };
    let newer_cursor = if let Some(last) = back.last()
        && (has_newer || has_visible_after(db, thread, last.id).await?)
    {
        Some(last.id)
    } else {
        None
    };
    Ok(EntryPage {
        entries: back,
        before: older_cursor,
        after: newer_cursor,
    })
}

const fn is_turn_start(entry: &Entry) -> bool {
    matches!(
        entry.data,
        NewEntry::Prompt { .. } | NewEntry::Continued | NewEntry::Resumed
    )
}

async fn has_visible_before(
    db: &mut dyn Executor,
    thread: ThreadId,
    id: EntryId,
) -> Result<bool, Error> {
    let field = StoredEntry::fields().id();
    Ok(visible_entries(thread)
        .filter(field.clone().lt(id.as_uuid().as_bytes().to_vec()))
        .select(field)
        .first()
        .exec(db)
        .await?
        .is_some())
}

async fn has_visible_after(
    db: &mut dyn Executor,
    thread: ThreadId,
    id: EntryId,
) -> Result<bool, Error> {
    let field = StoredEntry::fields().id();
    Ok(visible_entries(thread)
        .filter(field.clone().gt(id.as_uuid().as_bytes().to_vec()))
        .select(field)
        .first()
        .exec(db)
        .await?
        .is_some())
}

/// Reads incremental entries after `after`, stopping early when either `limit`
/// or `PAGE_WIRE_BYTES` is reached. Returns `(entries, has_more)`.
pub(in crate::workspace) async fn entries_after(
    db: &mut dyn Executor,
    thread: ThreadId,
    after: Option<EntryId>,
    limit: usize,
) -> Result<(Vec<Entry>, bool), Error> {
    const PAGE_BUDGET: usize = limits::PAGE_WIRE_BYTES;

    if StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
        .count()
        .exec(db)
        .await?
        == 0
    {
        return Err(Error::NoThread(thread));
    }
    let id = StoredEntry::fields().id();
    let mut query = thread_entries(thread);
    if let Some(after) = after {
        query = query.filter(id.clone().gt(after.as_uuid().as_bytes().to_vec()));
    }
    let fetched = sized_entries(db, query.order_by(id.asc()).limit(limit + 1)).await?;
    let mut entries = Vec::with_capacity(fetched.len().min(limit));
    let mut bytes = 0usize;
    let mut has_more = fetched.len() > limit;
    for (mut entry, stored_bytes) in fetched.into_iter().take(limit) {
        let size = projected_size(&mut entry, stored_bytes);
        let needed = size.saturating_add(usize::from(!entries.is_empty()));
        if !entries.is_empty() && bytes.saturating_add(needed) > PAGE_BUDGET {
            has_more = true;
            break;
        }
        bytes = bytes.saturating_add(needed);
        entries.push(entry);
    }
    Ok((entries, has_more))
}

impl StoredEntry {
    pub(super) fn projection(&self) -> Result<NewEntry, Error> {
        from_json(&self.data)
    }

    pub(super) async fn read_data(
        &self,
        blobs: &super::super::blobs::BlobStore,
    ) -> Result<NewEntry, Error> {
        match (&self.payload_blob, self.payload_bytes) {
            (Some(blob), Some(bytes)) => {
                let bytes = u64::try_from(bytes).map_err(Error::corrupt)?;
                serde_json::from_slice(&blobs.read(blob, bytes).await?).map_err(Error::corrupt)
            }
            (None, None) => self.projection(),
            _ => Err(Error::corrupt("incomplete transcript payload reference")),
        }
    }

    pub(super) async fn copy_to(
        &self,
        db: &mut dyn Executor,
        thread: ThreadId,
        id: EntryId,
    ) -> Result<(), Error> {
        Self::create()
            .id(id.as_uuid().as_bytes().to_vec())
            .thread(thread.as_uuid().as_bytes().to_vec())
            .data(self.data.as_str())
            .rev(0)
            .kind(self.kind)
            .tool_call(self.tool_call.clone())
            .payload_blob(self.payload_blob.clone())
            .payload_bytes(self.payload_bytes)
            .exec(db)
            .await?;
        Ok(())
    }

    pub(super) fn entry_id(&self) -> Result<EntryId, Error> {
        entry_id(&self.id)
    }
}

pub(super) fn thread_entries(
    thread: ThreadId,
) -> toasty::stmt::Query<toasty::stmt::List<StoredEntry>> {
    toasty::stmt::Query::<toasty::stmt::List<StoredEntry>>::all().filter(
        StoredEntry::fields()
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec()),
    )
}

fn visible_entries(thread: ThreadId) -> toasty::stmt::Query<toasty::stmt::List<StoredEntry>> {
    thread_entries(thread).filter(StoredEntry::fields().kind().ne(StoredEntryKind::ToolUpdate))
}

pub(super) fn entry_id(id: &[u8]) -> Result<EntryId, Error> {
    uuid::Uuid::from_slice(id)
        .map(EntryId::from_uuid)
        .map_err(Error::corrupt)
}

async fn sized_entries(
    db: &mut dyn Executor,
    query: toasty::stmt::Query<toasty::stmt::List<StoredEntry>>,
) -> Result<Vec<(Entry, u64)>, Error> {
    let fields = StoredEntry::fields();
    query
        .select((fields.id(), fields.data(), fields.payload_bytes()))
        .exec(db)
        .await?
        .into_iter()
        .map(|(id, text, full)| {
            Ok((
                Entry {
                    id: entry_id(&id)?,
                    full: full
                        .map(u64::try_from)
                        .transpose()
                        .map_err(Error::corrupt)?,
                    data: from_json(&text)?,
                },
                text.len() as u64,
            ))
        })
        .collect()
}

fn projected_size(entry: &mut Entry, stored_bytes: u64) -> usize {
    if entry.full.is_some() {
        serialized_len(entry)
    } else {
        preview(entry, stored_bytes)
    }
}

pub(in crate::workspace) async fn search(
    db: &mut toasty::Db,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>, Error> {
    use toasty::stmt::Value;

    let mut terms = String::new();
    for term in query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
    {
        if !terms.is_empty() {
            terms.push(' ');
        }
        terms.push('"');
        terms.push_str(term);
        terms.push('"');
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let limit =
        i64::try_from(limit).map_err(|_| Error::invalid("search limit exceeds SQLite range"))?;
    toasty::sql::query(
        "SELECT e.thread, e.id, snippet(search_entries, 0, char(1), char(2), '…', 32)
        FROM search_entries AS s JOIN entries AS e ON e.rowid = s.rowid
        WHERE search_entries MATCH ?1 ORDER BY bm25(search_entries), e.id DESC LIMIT ?2",
    )
    .bind(terms)
    .bind(limit)
    .exec(db)
    .await?
    .into_iter()
    .map(|row| {
        let Value::Record(row) = row else {
            return Err(Error::corrupt("expected an FTS search result record"));
        };
        let [
            Value::Bytes(thread),
            Value::Bytes(entry),
            Value::String(snippet),
        ] = <[Value; 3]>::try_from(row.fields)
            .map_err(|_| Error::corrupt("unexpected FTS search result width"))?
        else {
            return Err(Error::corrupt("unexpected FTS search result types"));
        };
        let (snippet, highlights) = extract_snippet_highlights(&snippet);
        Ok(SearchHit {
            thread: ThreadId::from_uuid(uuid::Uuid::from_slice(&thread).map_err(Error::corrupt)?),
            entry: EntryId::from_uuid(uuid::Uuid::from_slice(&entry).map_err(Error::corrupt)?),
            snippet,
            highlights,
        })
    })
    .collect()
}

/// Strips SQLite FTS5 `char(1)`/`char(2)` highlight markers into structured
/// UTF-8 byte spans and replaces remaining control characters with spaces.
fn extract_snippet_highlights(marked: &str) -> (String, Vec<viz_protocol::HighlightSpan>) {
    let one_line = |ch: char| if ch.is_control() { ' ' } else { ch };
    let mut snippet = String::with_capacity(marked.len());
    let mut highlights = Vec::new();
    let mut previous = 0;
    let mut start = None;
    for (index, marker) in marked.match_indices(['\u{1}', '\u{2}']) {
        snippet.extend(marked[previous..index].chars().map(one_line));
        previous = index + 1;
        if marker == "\u{1}" {
            start = Some(snippet.len());
        } else if let Some(begin) = start.take().filter(|&begin| begin < snippet.len())
            && let (Ok(start), Ok(end)) = (u32::try_from(begin), u32::try_from(snippet.len()))
        {
            highlights.push(viz_protocol::HighlightSpan { start, end });
        }
    }
    snippet.extend(marked[previous..].chars().map(one_line));
    (snippet, highlights)
}
