//! Transcript entries, tool patches, turn-aligned anchored pagination, and the
//! full-text search index.
//!
//! An entry too large for one wire page keeps a shortened projection inline,
//! for paging, and its full JSON in a blob, for the content channel.

use std::collections::HashMap;

use sqlx::SqliteConnection;
use viz_protocol::{Body, EntryAnchor, ToolCall, TranscriptEntry, limits, starts_turn};

use super::{
    entry_wire::{preview, project_data},
    from_json, require_thread,
};
use crate::{
    acp::Output,
    error::Error,
    wire::{Entry, EntryId, EntryPage, NewEntry, SearchHit, ThreadId},
    workspace::{
        StoredId, Workspace,
        blobs::{BlobFile, BlobStore, StagedBlob},
    },
};

/// The `entries.kind` an entry is stored under.
const fn kind(data: &NewEntry) -> &'static str {
    match data {
        NewEntry::Prompt { .. } => "prompt",
        NewEntry::Transcript(_) => "transcript",
        NewEntry::ToolUpdate { .. } => "tool_update",
        NewEntry::Run(_) => "run",
        NewEntry::Continued => "continued",
        NewEntry::Resumed => "resumed",
        NewEntry::TaskResult { .. } => "task_result",
    }
}

/// An entry's stored form, with its payload blob already written. The blob's
/// stage is adopted in the transaction that records the reference.
pub(in crate::workspace) struct PreparedEntry {
    data: String,
    blob: Option<StagedBlob>,
}

impl PreparedEntry {
    pub(in crate::workspace) fn inline(data: &NewEntry) -> Result<Self, Error> {
        Ok(Self {
            data: serde_json::to_string(data)?,
            blob: None,
        })
    }

    pub(in crate::workspace) async fn stage(
        blobs: &BlobStore,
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
        project_data(&mut projected, limits::ENTRY_WIRE_BUDGET);
        Ok(Self {
            data: serde_json::to_string(&projected)?,
            blob: Some(blobs.put(full.into_bytes()).await?),
        })
    }

    /// Records the payload blob, returning its id and size for the row.
    async fn record_blob(
        &self,
        db: &mut SqliteConnection,
    ) -> Result<(Option<&str>, Option<i64>), Error> {
        let Some(blob) = &self.blob else {
            return Ok((None, None));
        };
        blob.adopt(db, "application/json").await?;
        Ok((
            Some(&blob.id),
            Some(i64::try_from(blob.size).map_err(Error::corrupt)?),
        ))
    }
}

pub(in crate::workspace) async fn append_entry(
    db: &mut SqliteConnection,
    thread: ThreadId,
    data: &NewEntry,
    prepared: &PreparedEntry,
) -> Result<EntryId, Error> {
    let id = EntryId::new();
    let seq = insert(db, thread, id, data, prepared, None).await?;
    if let Some(text) = indexed_text(data) {
        index(db, seq, text).await?;
    }
    Ok(id)
}

async fn insert(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: EntryId,
    data: &NewEntry,
    prepared: &PreparedEntry,
    session: Option<&str>,
) -> Result<i64, Error> {
    let (blob, size) = prepared.record_blob(db).await?;
    let tool = match data {
        NewEntry::Transcript(TranscriptEntry {
            body: Body::Tool(call),
            ..
        }) => Some(call.id.as_str()),
        _ => None,
    };
    let __sqlx_arg111_0 = id.stored();
    let __sqlx_arg111_1 = thread.stored();
    let __sqlx_arg111_2 = prepared.data.as_str();
    let __sqlx_arg111_3 = kind(data);
    let __sqlx_arg111_4 = session.filter(|_| tool.is_some());
    let __sqlx_arg111_5 = tool;
    let __sqlx_arg111_6 = blob;
    let __sqlx_arg111_7 = size;
    Ok(sqlx::query_scalar!(
        "INSERT INTO entries (id, thread, data, kind, tool_session, tool_call, payload_blob,
            payload_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         RETURNING seq AS \"seq!: i64\"",
        __sqlx_arg111_0,
        __sqlx_arg111_1,
        __sqlx_arg111_2,
        __sqlx_arg111_3,
        __sqlx_arg111_4,
        __sqlx_arg111_5,
        __sqlx_arg111_6,
        __sqlx_arg111_7,
    )
    .fetch_one(db)
    .await?)
}

/// One stored entry: its inline JSON, where its full payload lives, and its
/// revision.
pub(super) struct EntryPayload {
    pub(super) data: String,
    pub(super) blob: Option<String>,
    pub(super) size: Option<u64>,
    pub(super) rev: u64,
}

impl EntryPayload {
    pub(super) fn open(&self, blobs: &BlobStore) -> Result<Option<BlobFile>, Error> {
        self.blob
            .as_deref()
            .map(|id| blobs.open_file(id))
            .transpose()
            .map_err(|error| Error::EntryPayload(Box::new(error)))
    }

    /// The full entry, from its blob descriptor when it spilled.
    async fn read(self, file: Option<BlobFile>) -> Result<NewEntry, Error> {
        match (file, self.size) {
            (Some(file), Some(size)) => {
                let bytes = file
                    .read(size)
                    .await
                    .map_err(|error| Error::EntryPayload(Box::new(error)))?;
                serde_json::from_slice(&bytes).map_err(Error::corrupt)
            }
            (None, None) => from_json(&self.data),
            _ => Err(Error::corrupt("incomplete transcript payload reference")),
        }
    }
}

pub(super) async fn entry_payload(
    db: &mut SqliteConnection,
    thread: ThreadId,
    entry: EntryId,
) -> Result<EntryPayload, Error> {
    let __sqlx_arg112_0 = entry.stored();
    let __sqlx_arg112_1 = thread.stored();
    let row = sqlx::query!(
        "SELECT data, payload_blob, payload_bytes, rev FROM entries
         WHERE id = ?1 AND thread = ?2",
        __sqlx_arg112_0,
        __sqlx_arg112_1,
    )
    .fetch_optional(db)
    .await?
    .ok_or_else(|| Error::not_found(format!("no entry {entry} in thread {thread}")))?;
    Ok(EntryPayload {
        data: row.data,
        blob: row.payload_blob,
        size: row
            .payload_bytes
            .map(|size| u64::try_from(size).map_err(Error::corrupt))
            .transpose()?,
        rev: row.rev.cast_unsigned(),
    })
}

/// One transcript output, staged and ready to commit with
/// [`Publication::publish`].
pub(in crate::workspace) struct Publication {
    entry: Option<PublicationEntry>,
    revision: Option<(EntryId, PreparedEntry, Option<String>)>,
}

struct PublicationEntry {
    data: NewEntry,
    prepared: PreparedEntry,
}

/// The tool entry a report revises.
enum Target {
    /// Committed before this batch, with its stored id and current record.
    Stored(EntryId, TranscriptEntry),
    /// Created earlier in this batch: the report folds into it before it is
    /// written, so it never needs an id before commit.
    Pending(usize),
}

/// Stages a batch of harness output for one write, folding tool reports into
/// the tool entries they revise.
///
/// New entries get their ids when [`Publication::publish`] inserts them, on
/// the writer: transcript order is commit order, so a watch that has seen an
/// entry has seen every entry committed before it. Only a thread's own worker
/// writes its tool entries, so the stored entry a report revises can be read
/// before the write that publishes the revision.
#[derive(Default)]
pub(in crate::workspace) struct Publisher {
    tools: HashMap<String, Target>,
    staged: Vec<Publication>,
}

impl Publisher {
    /// How many publications are staged.
    pub(in crate::workspace) const fn len(&self) -> usize {
        self.staged.len()
    }

    /// The staged publications, in output order.
    pub(in crate::workspace) fn finish(self) -> Vec<Publication> {
        self.staged
    }

    /// Stages one output.
    pub(in crate::workspace) async fn push(
        &mut self,
        workspace: &Workspace,
        thread: Option<ThreadId>,
        session: &str,
        output: Output,
    ) -> Result<(), Error> {
        let blobs = &workspace.blobs;
        let report = match output {
            Output::Entry(entry) => return self.push_entry(blobs, *entry).await,
            Output::ToolPatch(report) => report,
        };
        if let (Some(thread), false) = (thread, self.tools.contains_key(&report.id))
            && let Some(target) = stored_tool(workspace, thread, session, &report.id).await?
        {
            self.tools.insert(report.id.clone(), target);
        }
        match self.tools.get_mut(&report.id) {
            Some(Target::Pending(index)) => {
                let index = *index;
                let Some(PublicationEntry {
                    data: NewEntry::Transcript(original),
                    prepared,
                }) = &mut self.staged[index].entry
                else {
                    return Err(Error::corrupt(
                        "a pending tool target is not a staged entry",
                    ));
                };
                let Body::Tool(record) = &mut original.body else {
                    return Err(Error::corrupt("a pending tool target is not a tool"));
                };
                let updated = report.apply((**record).clone());
                if updated != **record {
                    **record = updated;
                    *prepared =
                        PreparedEntry::stage(blobs, &NewEntry::Transcript(original.clone()))
                            .await?;
                }
            }
            Some(Target::Stored(prior, original)) => {
                let Body::Tool(record) = &mut original.body else {
                    return Err(Error::corrupt("a stored tool target is not a tool"));
                };
                let updated = report.apply((**record).clone());
                if updated == **record {
                    return Ok(());
                }
                let title = (updated.title != record.title).then(|| updated.title.clone());
                **record = updated;
                let prior = *prior;
                let revised =
                    PreparedEntry::stage(blobs, &NewEntry::Transcript(original.clone())).await?;
                self.staged.push(Publication {
                    entry: None,
                    revision: Some((prior, revised, title)),
                });
            }
            None => {
                let (key, order, id) = (report.key.clone(), report.order, report.id.clone());
                let record = report.apply(ToolCall::new(id));
                let entry = TranscriptEntry {
                    key,
                    order,
                    body: Body::Tool(Box::new(record)),
                };
                self.push_entry(blobs, entry).await?;
            }
        }
        Ok(())
    }

    async fn push_entry(&mut self, blobs: &BlobStore, entry: TranscriptEntry) -> Result<(), Error> {
        if let Body::Tool(call) = &entry.body {
            self.tools
                .insert(call.id.clone(), Target::Pending(self.staged.len()));
        }
        let data = NewEntry::Transcript(entry);
        let prepared = PreparedEntry::stage(blobs, &data).await?;
        self.staged.push(Publication {
            entry: Some(PublicationEntry { data, prepared }),
            revision: None,
        });
        Ok(())
    }
}

/// The latest stored entry for tool call `call` in `session`, if it is a tool
/// entry.
async fn stored_tool(
    workspace: &Workspace,
    thread: ThreadId,
    session: &str,
    call: &str,
) -> Result<Option<Target>, Error> {
    let (session, call) = (session.to_owned(), call.to_owned());
    let blobs = workspace.blobs.clone();
    let previous = workspace
        .db
        .read(async move |db| {
            let __sqlx_arg113_0 = thread.stored();
            let __sqlx_arg113_1 = session;
            let __sqlx_arg113_2 = call;
            let prior = sqlx::query!(
                "SELECT id, data, payload_blob, payload_bytes, rev FROM entries
                 WHERE thread = ?1 AND tool_session = ?2 AND tool_call = ?3
                 ORDER BY id DESC LIMIT 1",
                __sqlx_arg113_0,
                __sqlx_arg113_1,
                __sqlx_arg113_2,
            )
            .fetch_optional(&mut *db)
            .await?;
            prior
                .map(|row| {
                    let payload = EntryPayload {
                        data: row.data,
                        blob: row.payload_blob,
                        size: row
                            .payload_bytes
                            .map(|size| u64::try_from(size).map_err(Error::corrupt))
                            .transpose()?,
                        rev: row.rev.cast_unsigned(),
                    };
                    let entry = EntryId::from_stored(&row.id)?;
                    let file = payload.open(&blobs)?;
                    Ok((entry, payload, file))
                })
                .transpose()
        })
        .await?;
    let Some((previous, payload, file)) = previous else {
        return Ok(None);
    };
    Ok(match payload.read(file).await? {
        NewEntry::Transcript(entry) if matches!(entry.body, Body::Tool(_)) => {
            Some(Target::Stored(previous, entry))
        }
        _ => None,
    })
}

impl Publication {
    pub(in crate::workspace) async fn publish(
        &self,
        db: &mut SqliteConnection,
        thread: ThreadId,
        session: &str,
    ) -> Result<(), Error> {
        if let Some((id, prepared, title)) = &self.revision {
            let (blob, bytes) = prepared.record_blob(db).await?;
            let __sqlx_arg114_0 = id.stored();
            let __sqlx_arg114_1 = prepared.data.as_str();
            let __sqlx_arg114_2 = blob;
            let __sqlx_arg114_3 = bytes;
            let seq = sqlx::query_scalar!(
                "UPDATE entries SET data = ?2, payload_blob = ?3, payload_bytes = ?4,
                    rev = rev + 1
                 WHERE id = ?1 RETURNING seq AS \"seq!: i64\"",
                __sqlx_arg114_0,
                __sqlx_arg114_1,
                __sqlx_arg114_2,
                __sqlx_arg114_3,
            )
            .fetch_optional(&mut *db)
            .await?
            .ok_or_else(|| Error::corrupt("missing tool entry"))?;
            if let Some(title) = title {
                sqlx::query("DELETE FROM search_entries WHERE rowid = ?1")
                    .bind(seq)
                    .execute(&mut *db)
                    .await?;
                index(db, seq, title).await?;
            }
        }
        if let Some(entry) = &self.entry {
            let seq = insert(
                db,
                thread,
                EntryId::new(),
                &entry.data,
                &entry.prepared,
                Some(session),
            )
            .await?;
            if let Some(text) = indexed_text(&entry.data) {
                index(db, seq, text).await?;
            }
        }
        Ok(())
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
async fn index(db: &mut SqliteConnection, rowid: i64, text: &str) -> Result<(), Error> {
    if !text.trim().is_empty() {
        let __sqlx_arg115_0 = rowid;
        let __sqlx_arg115_1 = text.replace(['\0', '\u{1}', '\u{2}'], " ");
        sqlx::query!(
            "INSERT INTO search_entries (rowid, text) VALUES (?1, ?2)",
            __sqlx_arg115_0,
            __sqlx_arg115_1,
        )
        .execute(db)
        .await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Direction {
    /// Older entries, newest first.
    Back,
    /// Newer entries, oldest first.
    Forward,
}

/// An entry row with the stored size of its inline JSON.
#[derive(Debug, sqlx::FromRow)]
struct SizedRow {
    id: Vec<u8>,
    data: String,
    payload_bytes: Option<i64>,
    rev: i64,
}

impl SizedRow {
    fn into_entry(self) -> Result<(Entry, u64), Error> {
        let id = EntryId::from_stored(&self.id)?;
        let stored = u64::try_from(self.data.len()).map_err(Error::corrupt)?;
        Ok((
            Entry {
                id,
                rev: self.rev.cast_unsigned(),
                full: self
                    .payload_bytes
                    .map(|size| u64::try_from(size).map_err(Error::corrupt))
                    .transpose()?,
                data: from_json(&self.data)?,
            },
            stored,
        ))
    }
}

/// Reads up to `limit` visible entries next to `anchor` (exclusive when
/// reading back, inclusive when `inclusive`), with each entry's stored size.
///
/// The comparison and order are a closed pair chosen by the direction; the
/// projection is the same constant query.
async fn visible(
    db: &mut SqliteConnection,
    thread: ThreadId,
    anchor: Option<EntryId>,
    direction: Direction,
    inclusive: bool,
    limit: usize,
) -> Result<Vec<(Entry, u64)>, Error> {
    let (comparison, order) = match (direction, inclusive) {
        (Direction::Back, false) => ("<", "DESC"),
        (Direction::Back, true) => ("<=", "DESC"),
        (Direction::Forward, false) => (">", "ASC"),
        (Direction::Forward, true) => (">=", "ASC"),
    };
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let sql = format!(
        "SELECT id, data, payload_bytes, rev FROM entries
         WHERE thread = ?1 AND kind <> 'tool_update' AND (?2 IS NULL OR id {comparison} ?2)
         ORDER BY id {order} LIMIT ?3"
    );
    let rows = sqlx::query_as::<_, SizedRow>(&sql)
        .bind(thread.stored())
        .bind(anchor.map(StoredId::stored))
        .bind(limit)
        .fetch_all(db)
        .await?;
    rows.into_iter().map(SizedRow::into_entry).collect()
}

pub(in crate::workspace) async fn changed_entry(
    db: &mut SqliteConnection,
    id: EntryId,
) -> Result<Option<(ThreadId, Entry)>, Error> {
    let __sqlx_arg116_0 = id.stored();
    let row = sqlx::query!(
        "SELECT id, data, payload_bytes, rev, thread FROM entries WHERE id = ?1",
        __sqlx_arg116_0,
    )
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let thread = ThreadId::from_stored(&row.thread)?;
    let (mut entry, stored) = SizedRow {
        id: row.id,
        data: row.data,
        payload_bytes: row.payload_bytes,
        rev: row.rev,
    }
    .into_entry()?;
    projected_size(&mut entry, stored);
    Ok(Some((thread, entry)))
}

/// Appends entries in order while they fit in `budget` bytes, counting the
/// `used` bytes already in `out`, but always at least one. Returns whether
/// entries were left over.
fn fill(
    fetched: Vec<(Entry, u64)>,
    limit: usize,
    budget: usize,
    mut used: usize,
    out: &mut Vec<Entry>,
) -> bool {
    let mut more = fetched.len() > limit;
    let started = out.len();
    for (mut entry, stored) in fetched.into_iter().take(limit) {
        let size = projected_size(&mut entry, stored);
        let needed = size.saturating_add(usize::from(!out.is_empty()));
        if out.len() > started && used.saturating_add(needed) > budget {
            more = true;
            break;
        }
        used = used.saturating_add(needed);
        out.push(entry);
    }
    more
}

const fn is_turn_start(entry: &Entry) -> bool {
    starts_turn(&entry.data)
}

/// A page cut short of a turn's start ends at the last turn start it holds, so
/// pages begin on turn boundaries.
fn align_to_turn(back: &mut Vec<Entry>) {
    if back.last().is_some_and(|oldest| !is_turn_start(oldest))
        && let Some(cut) = back.iter().rposition(is_turn_start)
    {
        back.truncate(cut + 1);
    }
}

async fn has_visible(
    db: &mut SqliteConnection,
    thread: ThreadId,
    from: EntryId,
    direction: Direction,
) -> Result<bool, Error> {
    Ok(!visible(db, thread, Some(from), direction, false, 1)
        .await?
        .is_empty())
}

/// Reads an anchored, turn-aligned page of projected entries bounded safely
/// below [`limits::MAX_MESSAGE_BYTES`].
pub(in crate::workspace) async fn entries(
    db: &mut SqliteConnection,
    thread: ThreadId,
    anchor: EntryAnchor,
    limit: usize,
    byte_budget: usize,
) -> Result<EntryPage, Error> {
    let budget = byte_budget.min(limits::PAGE_WIRE_BYTES);
    require_thread(db, thread).await?;
    match anchor {
        EntryAnchor::Latest => page_back(db, thread, None, limit, budget).await,
        EntryAnchor::Before { entry } => page_back(db, thread, Some(entry), limit, budget).await,
        EntryAnchor::After { entry } => page_forward(db, thread, entry, limit, budget).await,
        EntryAnchor::Around { entry } => page_around(db, thread, entry, limit, budget).await,
    }
}

async fn page_back(
    db: &mut SqliteConnection,
    thread: ThreadId,
    before: Option<EntryId>,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let fetched = visible(db, thread, before, Direction::Back, false, limit + 1).await?;
    let mut entries = Vec::with_capacity(fetched.len().min(limit));
    let has_older = fill(fetched, limit, budget, 0, &mut entries);
    if has_older {
        align_to_turn(&mut entries);
    }
    entries.reverse();
    let older = has_older
        .then(|| entries.first().map(|entry| entry.id))
        .flatten();
    let newer = match (before, entries.last()) {
        (Some(_), Some(last)) if has_visible(db, thread, last.id, Direction::Forward).await? => {
            Some(last.id)
        }
        _ => None,
    };
    Ok(EntryPage {
        entries,
        before: older,
        after: newer,
    })
}

async fn page_forward(
    db: &mut SqliteConnection,
    thread: ThreadId,
    after: EntryId,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let fetched = visible(
        db,
        thread,
        Some(after),
        Direction::Forward,
        false,
        limit + 1,
    )
    .await?;
    let mut entries = Vec::with_capacity(fetched.len().min(limit));
    let has_newer = fill(fetched, limit, budget, 0, &mut entries);
    let older = match entries.first() {
        Some(first) if has_visible(db, thread, first.id, Direction::Back).await? => Some(first.id),
        _ => None,
    };
    let newer = has_newer
        .then(|| entries.last().map(|entry| entry.id))
        .flatten();
    Ok(EntryPage {
        entries,
        before: older,
        after: newer,
    })
}

async fn page_around(
    db: &mut SqliteConnection,
    thread: ThreadId,
    target: EntryId,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let __sqlx_arg117_0 = thread.stored();
    let __sqlx_arg117_1 = target.stored();
    let turn_start: Option<Vec<u8>> = sqlx::query_scalar!(
        "SELECT id FROM entries
         WHERE thread = ?1 AND id <= ?2
           AND kind IN ('prompt', 'continued', 'resumed', 'task_result')
         ORDER BY id DESC LIMIT 1",
        __sqlx_arg117_0,
        __sqlx_arg117_1,
    )
    .fetch_optional(&mut *db)
    .await?;
    let turn_start = turn_start
        .as_deref()
        .map(EntryId::from_stored)
        .transpose()?;
    let half_limit = limit / 2;
    let half_budget = (budget / 2).max(limits::ENTRY_WIRE_BUDGET);
    let fetched = visible(
        db,
        thread,
        Some(target),
        Direction::Back,
        false,
        half_limit + 1,
    )
    .await?;
    let mut back = Vec::with_capacity(fetched.len().min(half_limit));
    // The target's own turn is kept whole, up to the full budget.
    let in_turn = |entry: &Entry| turn_start.is_some_and(|start| entry.id >= start);
    let mut back_bytes = 0;
    let mut has_older = fetched.len() > half_limit;
    for (mut entry, stored) in fetched.into_iter().take(half_limit) {
        let size = projected_size(&mut entry, stored);
        let needed = size.saturating_add(usize::from(!back.is_empty()));
        let over_half = back_bytes + needed > half_budget;
        if (!back.is_empty() && !in_turn(&entry) && over_half) || back_bytes + needed > budget {
            has_older = true;
            break;
        }
        back_bytes += needed;
        back.push(entry);
    }
    if has_older {
        align_to_turn(&mut back);
    }
    back.reverse();

    let forward_limit = limit - back.len();
    let fetched = visible(
        db,
        thread,
        Some(target),
        Direction::Forward,
        true,
        forward_limit + 1,
    )
    .await?;
    let has_newer = fill(fetched, forward_limit, budget, back_bytes, &mut back);
    let older = match back.first() {
        Some(first) if has_older || has_visible(db, thread, first.id, Direction::Back).await? => {
            Some(first.id)
        }
        _ => None,
    };
    let newer = match back.last() {
        Some(last) if has_newer || has_visible(db, thread, last.id, Direction::Forward).await? => {
            Some(last.id)
        }
        _ => None,
    };
    Ok(EntryPage {
        entries: back,
        before: older,
        after: newer,
    })
}

fn projected_size(entry: &mut Entry, stored_bytes: u64) -> usize {
    // A row can already carry `full` and a projection written by an older
    // build. Re-project unconditionally so the stored preview still obeys the
    // current wire budget.
    preview(entry, stored_bytes)
}

pub(in crate::workspace) async fn search(
    db: &mut SqliteConnection,
    query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>, Error> {
    let terms = query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(" ");
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let limit =
        i64::try_from(limit).map_err(|_| Error::invalid("search limit exceeds SQLite range"))?;
    let __sqlx_arg118_0 = terms;
    let __sqlx_arg118_1 = limit;
    let rows = sqlx::query!(
        "SELECT e.thread, e.id,
                COALESCE(snippet(search_entries, 0, char(1), char(2), '…', 32), '')
                    AS \"snippet!: String\"
         FROM search_entries AS s JOIN entries AS e ON e.rowid = s.rowid
         WHERE search_entries MATCH ?1 ORDER BY bm25(search_entries), e.id DESC LIMIT ?2",
        __sqlx_arg118_0,
        __sqlx_arg118_1,
    )
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| {
            let (snippet, highlights) = extract_snippet_highlights(&row.snippet);
            Ok(SearchHit {
                thread: ThreadId::from_stored(&row.thread)?,
                entry: EntryId::from_stored(&row.id)?,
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
