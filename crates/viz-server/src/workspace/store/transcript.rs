//! Transcript entries, tool patches, turn-aligned anchored pagination, and the
//! full-text search index.

use toasty::{Embed, Executor, Model};
use viz_protocol::{Body, EntryAnchor, ToolCall, TranscriptEntry, limits};

use super::{
    super::sql::{Conn, Row, exec, row},
    entry_payload::{self, Payload},
    entry_wire::{preview, serialized_len},
    from_json,
    threads::StoredThread,
};
use crate::{
    acp::Output,
    error::Error,
    wire::{Entry, EntryId, EntryPage, NewEntry, SearchHit, ThreadId, ToolCallStatus},
};

#[derive(Debug, Embed)]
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
    kind: StoredEntryKind,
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
        entry_payload::project(&mut projected);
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
    let (blob, size) = if let Some((blob, size, _lease)) = &prepared.blob {
        super::super::attachments::record_blob(
            db,
            blob.clone(),
            *size,
            "application/json".to_owned(),
            super::now(),
        )
        .await?;
        (
            Some(blob.clone()),
            Some(i64::try_from(*size).map_err(Error::corrupt)?),
        )
    } else {
        (None, None)
    };
    let id = EntryId::new();
    let entry = StoredEntry::create()
        .id(id.as_uuid().as_bytes().to_vec())
        .thread(thread.as_uuid().as_bytes().to_vec())
        .data(prepared.data.as_str())
        .rev(0)
        .kind(StoredEntryKind::from(data))
        .payload_blob(blob)
        .payload_bytes(size)
        .exec(db)
        .await?;
    if let Some(text) = indexed_text(data).filter(|text| !text.trim().is_empty()) {
        let text = text.replace(['\0', '\u{1}', '\u{2}'], " ");
        SearchEntry::create()
            .seq(entry.seq)
            .text(text)
            .exec(db)
            .await?;
    }
    Ok(id)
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

pub(in crate::workspace) fn publish(
    db: &Conn,
    thread: ThreadId,
    session: &str,
    output: Output,
) -> Result<Option<(String, ToolCallStatus)>, Error> {
    let (entry, patch) = match output {
        Output::Entry(entry) => (NewEntry::Transcript(*entry), None),
        Output::ToolPatch(report) => {
            let report_key = report.key.clone();
            let report_order = report.order;
            let previous = row(
                db,
                "SELECT id, data, payload_blob, payload_bytes, rowid FROM entries WHERE thread = ?1 AND tool_session = ?2
                 AND tool_call = ?3 ORDER BY id DESC LIMIT 1",
                [thread.into(), session.into(), report.id.as_str().into()],
            )?
            .map(|row| Ok::<_, Error>((row.i64(4)?, decode_raw_entry(db, row)?)))
            .transpose()?;
            if let Some((
                rowid,
                Entry {
                    id,
                    data: NewEntry::Transcript(mut original),
                    ..
                },
            )) = previous
                && let Body::Tool(record) = &mut original.body
            {
                let updated = report.apply((**record).clone());
                let patch = Some((updated.id.clone(), updated.status));
                if updated == **record {
                    return Ok(patch);
                }
                let title_changed = updated.title != record.title;
                **record = updated.clone();
                let payload = Payload::store(db, &NewEntry::Transcript(original))?;
                exec(
                    db,
                    "UPDATE entries SET data = ?2, payload_blob = ?3, payload_bytes = ?4,
                     rev = rev + 1 WHERE id = ?1",
                    [
                        id.into(),
                        payload.data.into(),
                        payload.blob.into(),
                        payload.bytes.into(),
                    ],
                )?;
                if title_changed {
                    exec(
                        db,
                        "DELETE FROM search_entries WHERE rowid = ?1",
                        [rowid.into()],
                    )?;
                    index(db, rowid, &updated.title)?;
                }
                (
                    NewEntry::ToolUpdate {
                        entry: id,
                        record: Box::new(updated),
                    },
                    patch,
                )
            } else {
                let call = ToolCall::new(report.id.clone());
                let record = report.apply(call);
                let patch = Some((record.id.clone(), record.status));
                let entry = TranscriptEntry {
                    key: report_key,
                    order: report_order,
                    body: Body::Tool(Box::new(record)),
                };
                (NewEntry::Transcript(entry), patch)
            }
        }
    };
    append_indexed(db, thread, &entry, Some(session))?;
    Ok(patch)
}

pub(in crate::workspace) fn append(
    db: &Conn,
    thread: ThreadId,
    data: &NewEntry,
) -> Result<EntryId, Error> {
    append_indexed(db, thread, data, None)
}

/// Inserts the entry and records the fields used to find it in the transcript.
pub(super) fn insert(
    db: &Conn,
    thread: ThreadId,
    data: &NewEntry,
    session: Option<&str>,
) -> Result<(EntryId, i64), Error> {
    let kind = match data {
        NewEntry::Prompt { .. } => "prompt",
        NewEntry::Transcript(_) => "transcript",
        NewEntry::ToolUpdate { .. } => "tool_update",
        NewEntry::Run(_) => "run",
        NewEntry::Continued => "continued",
        NewEntry::Resumed => "resumed",
        NewEntry::TaskResult { .. } => "task_result",
    };
    let tool = match data {
        NewEntry::Transcript(TranscriptEntry {
            body: Body::Tool(call),
            ..
        }) => Some(call.id.as_str()),
        _ => None,
    };
    let id = EntryId::new();
    let payload = Payload::store(db, data)?;
    let rowid = row(
        db,
        "INSERT INTO entries (id, thread, data, kind, tool_session, tool_call, payload_blob, payload_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING rowid",
        [
            id.into(),
            thread.into(),
            payload.data.into(),
            kind.into(),
            session.filter(|_| tool.is_some()).into(),
            tool.into(),
            payload.blob.into(),
            payload.bytes.into(),
        ],
    )?
    .expect("entry INSERT RETURNING yielded one row")
    .i64(0)?;
    Ok((id, rowid))
}

fn append_indexed(
    db: &Conn,
    thread: ThreadId,
    data: &NewEntry,
    session: Option<&str>,
) -> Result<EntryId, Error> {
    let (id, rowid) = insert(db, thread, data, session)?;
    if let Some(text) = indexed_text(data) {
        index(db, rowid, text)?;
    }
    Ok(id)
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
fn index(db: &Conn, rowid: i64, text: &str) -> Result<(), Error> {
    if !text.trim().is_empty() {
        let text = if text.contains(['\0', '\u{1}', '\u{2}']) {
            text.replace(['\0', '\u{1}', '\u{2}'], " ").into()
        } else {
            text.into()
        };
        exec(
            db,
            "INSERT INTO search_entries (rowid, text) VALUES (?1, ?2)",
            [rowid.into(), text],
        )?;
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
    let half_limit = (limit / 2).max(1);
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

    let fwd_limit = limit.saturating_sub(back.len()).max(1);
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

fn decode_raw_entry(db: &Conn, mut row: Row) -> Result<Entry, Error> {
    Ok(Entry {
        id: row.id(0)?,
        full: None,
        data: entry_payload::decode(db, &row.str(1)?, row.opt_str(2)?, row.opt_u64(3)?)?,
    })
}

fn thread_entries(thread: ThreadId) -> toasty::stmt::Query<toasty::stmt::List<StoredEntry>> {
    toasty::stmt::Query::<toasty::stmt::List<StoredEntry>>::all().filter(
        StoredEntry::fields()
            .thread()
            .eq(thread.as_uuid().as_bytes().to_vec()),
    )
}

fn visible_entries(thread: ThreadId) -> toasty::stmt::Query<toasty::stmt::List<StoredEntry>> {
    thread_entries(thread).filter(StoredEntry::fields().kind().ne(StoredEntryKind::ToolUpdate))
}

fn entry_id(id: &[u8]) -> Result<EntryId, Error> {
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
        Ok(SearchHit {
            thread: ThreadId::from_uuid(uuid::Uuid::from_slice(&thread).map_err(Error::corrupt)?),
            entry: EntryId::from_uuid(uuid::Uuid::from_slice(&entry).map_err(Error::corrupt)?),
            snippet,
        })
    })
    .collect()
}
