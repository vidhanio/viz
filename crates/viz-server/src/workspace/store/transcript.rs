//! Transcript entries, tool patches, turn-aligned anchored pagination, and the
//! full-text search index.
//!
//! An entry too large for one wire page keeps a shortened projection inline,
//! for paging, and its full JSON in a blob, for the content channel.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use viz_protocol::{Body, EntryAnchor, ToolCall, TranscriptEntry, limits, starts_turn};

use super::{
    entry_wire::{bound_tool_content, preview, serialized_len, shorten},
    from_json, now, require_thread,
};
use crate::{
    acp::Output,
    error::Error,
    wire::{Entry, EntryId, EntryPage, NewEntry, SearchHit, ThreadId, ToolCallStatus},
    workspace::{Workspace, attachments, blobs::BlobStore, reconcile::BlobPermit},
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
/// lease lasts until this is dropped, after the row referencing it commits.
pub(in crate::workspace) struct PreparedEntry {
    data: String,
    blob: Option<(String, u64, BlobPermit)>,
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
        shorten(&mut projected, true);
        bound_tool_content(&mut projected);
        Ok(Self {
            data: serde_json::to_string(&projected)?,
            blob: Some(blobs.put(full.into_bytes()).await?),
        })
    }

    /// Records the payload blob, returning its id and size for the row.
    fn record_blob(&self, db: &Connection) -> Result<(Option<&str>, Option<i64>), Error> {
        let Some((blob, size, _lease)) = &self.blob else {
            return Ok((None, None));
        };
        attachments::record_blob(db, blob, *size, "application/json", now())?;
        Ok((
            Some(blob),
            Some(i64::try_from(*size).map_err(Error::corrupt)?),
        ))
    }
}

pub(in crate::workspace) fn append_entry(
    db: &Connection,
    thread: ThreadId,
    data: &NewEntry,
    prepared: &PreparedEntry,
) -> Result<EntryId, Error> {
    let id = EntryId::new();
    let seq = insert(db, thread, id, data, prepared, None)?;
    if let Some(text) = indexed_text(data) {
        index(db, seq, text)?;
    }
    Ok(id)
}

fn insert(
    db: &Connection,
    thread: ThreadId,
    id: EntryId,
    data: &NewEntry,
    prepared: &PreparedEntry,
    session: Option<&str>,
) -> Result<i64, Error> {
    let (blob, size) = prepared.record_blob(db)?;
    let tool = match data {
        NewEntry::Transcript(TranscriptEntry {
            body: Body::Tool(call),
            ..
        }) => Some(call.id.as_str()),
        _ => None,
    };
    db.prepare_cached(
        "INSERT INTO entries (id, thread, data, kind, tool_session, tool_call, payload_blob,
            payload_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        id,
        thread,
        prepared.data,
        kind(data),
        session.filter(|_| tool.is_some()),
        tool,
        blob,
        size,
    ])?;
    Ok(db.last_insert_rowid())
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
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            data: row.get(0)?,
            blob: row.get(1)?,
            size: row.get::<_, Option<i64>>(2)?.map(i64::cast_unsigned),
            rev: row.get::<_, i64>(3)?.cast_unsigned(),
        })
    }

    /// The full entry, from its blob when it spilled.
    async fn read(self, blobs: &BlobStore) -> Result<NewEntry, Error> {
        match (self.blob, self.size) {
            (Some(blob), Some(size)) => {
                let bytes = blobs.read(&blob, size).await.map_err(|error| {
                    Error::unavailable(format!("reading entry payload: {error}"))
                })?;
                serde_json::from_slice(&bytes).map_err(Error::corrupt)
            }
            (None, None) => from_json(&self.data),
            _ => Err(Error::corrupt("incomplete transcript payload reference")),
        }
    }
}

pub(super) fn entry_payload(
    db: &Connection,
    thread: ThreadId,
    entry: EntryId,
) -> Result<EntryPayload, Error> {
    db.prepare_cached(
        "SELECT data, payload_blob, payload_bytes, rev FROM entries WHERE id = ?1 AND thread = ?2",
    )?
    .query_row(params![entry, thread], EntryPayload::from_row)
    .optional()?
    .ok_or_else(|| Error::not_found(format!("no entry {entry} in thread {thread}")))
}

type ToolPatch = (String, ToolCallStatus);

/// One transcript output, staged and ready to commit with
/// [`Publication::publish`].
pub(in crate::workspace) struct Publication {
    entry: Option<PublicationEntry>,
    revision: Option<(EntryId, PreparedEntry, Option<String>)>,
    patch: Option<ToolPatch>,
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
                    unreachable!("a pending tool target is a staged transcript entry");
                };
                let Body::Tool(record) = &mut original.body else {
                    unreachable!("a pending tool target is a tool entry");
                };
                let updated = report.apply((**record).clone());
                let patch = Some((updated.id.clone(), updated.status));
                if updated != **record {
                    **record = updated;
                    *prepared =
                        PreparedEntry::stage(blobs, &NewEntry::Transcript(original.clone()))
                            .await?;
                }
                self.staged.push(Publication {
                    entry: None,
                    revision: None,
                    patch,
                });
            }
            Some(Target::Stored(prior, original)) => {
                let Body::Tool(record) = &mut original.body else {
                    unreachable!("a stored tool target is a tool entry");
                };
                let updated = report.apply((**record).clone());
                let patch = Some((updated.id.clone(), updated.status));
                if updated == **record {
                    self.staged.push(Publication {
                        entry: None,
                        revision: None,
                        patch,
                    });
                    return Ok(());
                }
                let title = (updated.title != record.title).then(|| updated.title.clone());
                **record = updated.clone();
                let prior = *prior;
                let revised =
                    PreparedEntry::stage(blobs, &NewEntry::Transcript(original.clone())).await?;
                let data = NewEntry::ToolUpdate {
                    entry: prior,
                    record: Box::new(updated),
                };
                let prepared = PreparedEntry::stage(blobs, &data).await?;
                self.staged.push(Publication {
                    entry: Some(PublicationEntry { data, prepared }),
                    revision: Some((prior, revised, title)),
                    patch,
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
        let patch = match &entry.body {
            Body::Tool(call) => {
                self.tools
                    .insert(call.id.clone(), Target::Pending(self.staged.len()));
                Some((call.id.clone(), call.status))
            }
            _ => None,
        };
        let data = NewEntry::Transcript(entry);
        let prepared = PreparedEntry::stage(blobs, &data).await?;
        self.staged.push(Publication {
            entry: Some(PublicationEntry { data, prepared }),
            revision: None,
            patch,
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
    let previous = workspace
        .db
        .read(move |db| {
            db.prepare_cached(
                "SELECT id, data, payload_blob, payload_bytes, rev FROM entries
                 WHERE thread = ?1 AND tool_session = ?2 AND tool_call = ?3
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![thread, session, call], |row| {
                Ok((
                    row.get::<_, EntryId>(0)?,
                    EntryPayload {
                        data: row.get(1)?,
                        blob: row.get(2)?,
                        size: row.get::<_, Option<i64>>(3)?.map(i64::cast_unsigned),
                        rev: row.get::<_, i64>(4)?.cast_unsigned(),
                    },
                ))
            })
            .optional()
            .map_err(Error::from)
        })
        .await?;
    let Some((previous, payload)) = previous else {
        return Ok(None);
    };
    Ok(match payload.read(&workspace.blobs).await? {
        NewEntry::Transcript(entry) if matches!(entry.body, Body::Tool(_)) => {
            Some(Target::Stored(previous, entry))
        }
        _ => None,
    })
}

impl Publication {
    pub(in crate::workspace) fn publish(
        &self,
        db: &Connection,
        thread: ThreadId,
        session: &str,
    ) -> Result<Option<ToolPatch>, Error> {
        if let Some((id, prepared, title)) = &self.revision {
            let (blob, bytes) = prepared.record_blob(db)?;
            let seq: i64 = db
                .prepare_cached(
                    "UPDATE entries SET data = ?2, payload_blob = ?3, payload_bytes = ?4,
                        rev = rev + 1
                     WHERE id = ?1 RETURNING seq",
                )?
                .query_row(params![id, prepared.data, blob, bytes], |row| row.get(0))
                .optional()?
                .ok_or_else(|| Error::corrupt("missing tool entry"))?;
            if let Some(title) = title {
                db.execute("DELETE FROM search_entries WHERE rowid = ?1", [seq])?;
                index(db, seq, title)?;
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
            )?;
            if let Some(text) = indexed_text(&entry.data) {
                index(db, seq, text)?;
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
fn index(db: &Connection, rowid: i64, text: &str) -> Result<(), Error> {
    if !text.trim().is_empty() {
        db.prepare_cached("INSERT INTO search_entries (rowid, text) VALUES (?1, ?2)")?
            .execute(params![rowid, text.replace(['\0', '\u{1}', '\u{2}'], " ")])?;
    }
    Ok(())
}

pub(in crate::workspace) fn latest_entry_id(
    db: &Connection,
    thread: ThreadId,
) -> Result<Option<EntryId>, Error> {
    Ok(db
        .prepare_cached("SELECT id FROM entries WHERE thread = ?1 ORDER BY id DESC LIMIT 1")?
        .query_row([thread], |row| row.get(0))
        .optional()?)
}

/// Reads a single stored entry without wire projection trimming (used by MCP
/// `thread_read` whole-entry inspection).
pub(in crate::workspace) async fn read_entry_raw(
    workspace: &Workspace,
    thread: ThreadId,
    entry: EntryId,
) -> Result<Entry, Error> {
    let _files = workspace.leases.read_blob_files().await;
    let payload = workspace
        .db
        .read(move |db| entry_payload(db, thread, entry))
        .await?;
    Ok(Entry {
        id: entry,
        full: None,
        data: payload.read(&workspace.blobs).await?,
    })
}

/// Which way a page reads from its anchor.
#[derive(Clone, Copy)]
enum Direction {
    /// Older entries, newest first.
    Back,
    /// Newer entries, oldest first.
    Forward,
}

/// Reads up to `limit` visible entries next to `anchor` (exclusive when
/// reading back, inclusive when `inclusive`), with each entry's stored size.
fn visible(
    db: &Connection,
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
    db.prepare_cached(&format!(
        "SELECT id, data, payload_bytes FROM entries
         WHERE thread = ?1 AND kind <> 'tool_update' AND (?2 IS NULL OR id {comparison} ?2)
         ORDER BY id {order} LIMIT ?3"
    ))?
    .query_map(params![thread, anchor, limit], sized_entry)?
    .map(|row| row?)
    .collect()
}

fn sized_entry(row: &Row<'_>) -> rusqlite::Result<Result<(Entry, u64), Error>> {
    let id: EntryId = row.get(0)?;
    let data: String = row.get(1)?;
    let full: Option<i64> = row.get(2)?;
    let stored = data.len() as u64;
    Ok(from_json(&data).map(|data| {
        (
            Entry {
                id,
                full: full.map(i64::cast_unsigned),
                data,
            },
            stored,
        )
    }))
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

fn has_visible(
    db: &Connection,
    thread: ThreadId,
    from: EntryId,
    direction: Direction,
) -> Result<bool, Error> {
    Ok(!visible(db, thread, Some(from), direction, false, 1)?.is_empty())
}

/// Reads an anchored, turn-aligned page of projected entries bounded safely
/// below [`limits::MAX_WS_FRAME`].
pub(in crate::workspace) fn entries(
    db: &Connection,
    thread: ThreadId,
    anchor: EntryAnchor,
    limit: usize,
    byte_budget: usize,
) -> Result<EntryPage, Error> {
    let budget = byte_budget.min(limits::PAGE_WIRE_BYTES);
    require_thread(db, thread)?;
    match anchor {
        EntryAnchor::Latest => page_back(db, thread, None, limit, budget),
        EntryAnchor::Before { entry } => page_back(db, thread, Some(entry), limit, budget),
        EntryAnchor::After { entry } => page_forward(db, thread, entry, limit, budget),
        EntryAnchor::Around { entry } => page_around(db, thread, entry, limit, budget),
    }
}

fn page_back(
    db: &Connection,
    thread: ThreadId,
    before: Option<EntryId>,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let fetched = visible(db, thread, before, Direction::Back, false, limit + 1)?;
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
        (Some(_), Some(last)) if has_visible(db, thread, last.id, Direction::Forward)? => {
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

fn page_forward(
    db: &Connection,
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
    )?;
    let mut entries = Vec::with_capacity(fetched.len().min(limit));
    let has_newer = fill(fetched, limit, budget, 0, &mut entries);
    let older = match entries.first() {
        Some(first) if has_visible(db, thread, first.id, Direction::Back)? => Some(first.id),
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

fn page_around(
    db: &Connection,
    thread: ThreadId,
    target: EntryId,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let turn_start: Option<EntryId> = db
        .prepare_cached(
            "SELECT id FROM entries
             WHERE thread = ?1 AND id <= ?2
               AND kind IN ('prompt', 'continued', 'resumed', 'task_result')
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row(params![thread, target], |row| row.get(0))
        .optional()?;
    let half_limit = limit / 2;
    let half_budget = (budget / 2).max(limits::ENTRY_WIRE_BUDGET);
    let fetched = visible(
        db,
        thread,
        Some(target),
        Direction::Back,
        false,
        half_limit + 1,
    )?;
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
    )?;
    let has_newer = fill(fetched, forward_limit, budget, back_bytes, &mut back);
    let older = match back.first() {
        Some(first) if has_older || has_visible(db, thread, first.id, Direction::Back)? => {
            Some(first.id)
        }
        _ => None,
    };
    let newer = match back.last() {
        Some(last) if has_newer || has_visible(db, thread, last.id, Direction::Forward)? => {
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

/// Reads incremental entries after `after`, stopping early when either `limit`
/// or `PAGE_WIRE_BYTES` is reached. Returns `(entries, has_more)`.
pub(in crate::workspace) fn entries_after(
    db: &Connection,
    thread: ThreadId,
    after: Option<EntryId>,
    limit: usize,
) -> Result<(Vec<Entry>, bool), Error> {
    require_thread(db, thread)?;
    let fetched = db
        .prepare_cached(
            "SELECT id, data, payload_bytes FROM entries
             WHERE thread = ?1 AND (?2 IS NULL OR id > ?2) ORDER BY id LIMIT ?3",
        )?
        .query_map(
            params![thread, after, i64::try_from(limit + 1).unwrap_or(i64::MAX)],
            sized_entry,
        )?
        .map(|row| row?)
        .collect::<Result<Vec<_>, Error>>()?;
    let mut entries = Vec::with_capacity(fetched.len().min(limit));
    let has_more = fill(fetched, limit, limits::PAGE_WIRE_BYTES, 0, &mut entries);
    Ok((entries, has_more))
}

fn projected_size(entry: &mut Entry, stored_bytes: u64) -> usize {
    if entry.full.is_some() {
        serialized_len(entry)
    } else {
        preview(entry, stored_bytes)
    }
}

pub(in crate::workspace) fn search(
    db: &Connection,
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
    db.prepare_cached(
        "SELECT e.thread, e.id, snippet(search_entries, 0, char(1), char(2), '…', 32)
         FROM search_entries AS s JOIN entries AS e ON e.rowid = s.rowid
         WHERE search_entries MATCH ?1 ORDER BY bm25(search_entries), e.id DESC LIMIT ?2",
    )?
    .query_map(params![terms, limit], |row| {
        let (snippet, highlights) = extract_snippet_highlights(&row.get::<_, String>(2)?);
        Ok(SearchHit {
            thread: row.get(0)?,
            entry: row.get(1)?,
            snippet,
            highlights,
        })
    })?
    .collect::<rusqlite::Result<_>>()
    .map_err(Error::from)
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
