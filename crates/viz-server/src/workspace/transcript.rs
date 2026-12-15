//! Transcript entries, tool patches, turn-aligned anchored pagination, and the
//! full-text search index.
//!
//! An entry too large for one wire page keeps a shortened projection inline,
//! for paging, and its full JSON in a blob, for the content channel.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;
use sqlx::SqliteConnection;
use viz_protocol::{
    BlobDigest, Body, Compaction, ContentBlock, ContentKind, EntryAnchor, EntryData, EntryId,
    LiveTurn, Media, Plan, PlanContent, Segment, SessionMessageRecord, ThreadId, ToolCall,
    ToolContent, ToolDiff, TranscriptEntry, limits, starts_turn,
};
use viz_transcript::Seed;

use super::{Workspace, db::Tx, entry_store, threads::require_thread};
use crate::{
    acp::Output,
    error::Error,
    wire::{Entry, EntryPage, NewEntry, SearchHit},
    workspace::{
        StoredId,
        blobs::{BlobFile, BlobStore},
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
        NewEntry::Reply { .. } => "reply",
    }
}

/// An entry's spilled payload blob digest and validated byte length.
struct SpilledPayload {
    id: BlobDigest,
    bytes: i64,
}

/// An entry's stored form, with its id reserved and spilled payload blob
/// already committed.
pub(in crate::workspace) struct PreparedEntry {
    id: EntryId,
    data: String,
    kind: &'static str,
    tool_call: Option<String>,
    search_text: Option<String>,
    payload: Option<SpilledPayload>,
    /// The blobs the full entry names, for `blob_refs`.
    blobs: Vec<BlobDigest>,
}

impl PreparedEntry {
    pub(in crate::workspace) fn inline(data: &NewEntry) -> Result<Self, Error> {
        let tool_call = match data {
            NewEntry::Transcript(TranscriptEntry {
                body: Body::Tool(call),
                ..
            }) => Some(call.id.clone()),
            NewEntry::Transcript(_)
            | NewEntry::Prompt { .. }
            | NewEntry::ToolUpdate { .. }
            | NewEntry::Run(_)
            | NewEntry::Continued
            | NewEntry::Resumed
            | NewEntry::TaskResult { .. }
            | NewEntry::Reply { .. } => None,
        };
        Ok(Self {
            id: EntryId::new(),
            data: entry_store::encode(data)?,
            kind: kind(data),
            tool_call,
            search_text: indexed_text(data).map(str::to_owned),
            payload: None,
            blobs: entry_store::blobs(data),
        })
    }

    /// The id this entry will be stored under.
    pub(in crate::workspace) const fn id(&self) -> EntryId {
        self.id
    }

    pub(in crate::workspace) async fn stage(
        blobs: &BlobStore,
        data: &NewEntry,
    ) -> Result<Self, Error> {
        let mut prepared = Self::inline(data)?;
        if prepared.data.len() > limits::ENTRY_WIRE_BUDGET {
            let mut projected = data.clone();
            project_data(&mut projected, limits::ENTRY_WIRE_BUDGET);
            let stored = blobs
                .put(prepared.data.into_bytes(), "application/json")
                .await?;
            let bytes = i64::try_from(stored.size).map_err(Error::corrupt)?;
            prepared.data = entry_store::encode(&projected)?;
            prepared.payload = Some(SpilledPayload {
                id: stored.id,
                bytes,
            });
        }
        Ok(prepared)
    }

    fn payload_id(&self) -> Option<&str> {
        self.payload.as_ref().map(|payload| payload.id.as_str())
    }

    fn payload_bytes(&self) -> Option<i64> {
        self.payload.as_ref().map(|payload| payload.bytes)
    }

    /// Appends the entry to `thread`; a tool call is keyed by `session` too.
    pub(super) async fn insert(
        self,
        tx: &mut Tx,
        thread: ThreadId,
        session: Option<&str>,
    ) -> Result<EntryId, Error> {
        let id = self.id;
        let id_key = id.stored();
        let thread_key = thread.stored();
        let blob = self.payload_id();
        let size = self.payload_bytes();
        let tool_session = session.filter(|_| self.tool_call.is_some());
        let seq = sqlx::query_scalar!(
            "INSERT INTO entries (id, thread, data, kind, tool_session, tool_call, payload_blob,
                payload_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             RETURNING seq AS \"seq!: i64\"",
            id_key,
            thread_key,
            self.data,
            self.kind,
            tool_session,
            self.tool_call,
            blob,
            size,
        )
        .fetch_one(&mut **tx)
        .await?;
        tx.dirty.entry(id);
        self.name_blobs(tx, id).await?;
        if let Some(text) = self.search_text {
            index(tx, seq, &text).await?;
        }
        Ok(id)
    }

    /// Records the blobs this entry names and its spilled payload against
    /// stored entry `id`, replacing any it referenced before.
    async fn name_blobs(&self, db: &mut SqliteConnection, id: EntryId) -> Result<(), Error> {
        let id_key = id.stored();
        sqlx::query!(
            "DELETE FROM blob_refs
             WHERE owner_kind IN ('entry', 'payload') AND owner_id = ?1",
            id_key,
        )
        .execute(&mut *db)
        .await?;
        for blob in &self.blobs {
            let blob = blob.as_str();
            sqlx::query!(
                "INSERT OR IGNORE INTO blob_refs (owner_kind, owner_id, digest)
                 VALUES ('entry', ?1, ?2)",
                id_key,
                blob,
            )
            .execute(&mut *db)
            .await?;
        }
        if let Some(blob) = self.payload_id() {
            sqlx::query!(
                "INSERT OR IGNORE INTO blob_refs (owner_kind, owner_id, digest)
                 VALUES ('payload', ?1, ?2)",
                id_key,
                blob,
            )
            .execute(&mut *db)
            .await?;
        }
        Ok(())
    }
}

/// Remaps a cloned entry's stored JSON: a compaction's covered entry follows
/// the cloned entry ids, and disappears when its target is outside the slice.
/// Also reports whether a spilled compaction payload must be rewritten too.
fn clone_entry_data(
    data: String,
    map: &HashMap<EntryId, EntryId>,
) -> Result<(String, bool), Error> {
    match entry_store::decode(data.as_bytes())? {
        EntryData::Transcript(mut entry) if matches!(entry.body, Body::Compaction(_)) => {
            let remapped = match &mut entry.body {
                Body::Compaction(compaction) if compaction.covered_through.is_some() => {
                    compaction.covered_through = compaction
                        .covered_through
                        .and_then(|covered| map.get(&covered).copied());
                    true
                }
                Body::Compaction(_)
                | Body::Thought(_)
                | Body::Media(_)
                | Body::Text(_)
                | Body::Tool(_)
                | Body::Plan(_)
                | Body::SessionMessage(_) => false,
            };
            Ok((
                entry_store::encode(&EntryData::Transcript(entry))?,
                remapped,
            ))
        }
        EntryData::Transcript(_)
        | EntryData::Prompt { .. }
        | EntryData::ToolUpdate { .. }
        | EntryData::Run(_)
        | EntryData::Continued
        | EntryData::Resumed
        | EntryData::TaskResult { .. }
        | EntryData::Reply { .. } => Ok((data, false)),
    }
}

/// Rewrites a spilled compaction payload with its cloned covered entry id,
/// returning the new blob digest and byte length.
async fn rewrite_compaction_payload(
    db: &mut SqliteConnection,
    blobs: &BlobStore,
    old: &str,
    old_bytes: i64,
    map: &HashMap<EntryId, EntryId>,
) -> Result<(String, i64), Error> {
    let old = BlobDigest::try_from(old.to_owned()).map_err(Error::corrupt)?;
    let size = u64::try_from(old_bytes).map_err(Error::corrupt)?;
    let bytes = blobs.open_file(&old)?.read(size).await?;
    let EntryData::Transcript(mut entry) = entry_store::decode(&bytes)? else {
        return Err(Error::corrupt(
            "a spilled compaction payload did not decode to a transcript entry",
        ));
    };
    let Body::Compaction(compaction) = &mut entry.body else {
        return Err(Error::corrupt(
            "a spilled compaction payload does not hold a compaction",
        ));
    };
    compaction.covered_through = compaction
        .covered_through
        .and_then(|covered| map.get(&covered).copied());
    let encoded = entry_store::encode(&EntryData::Transcript(entry))?;
    let stored = blobs
        .put_in(db, encoded.into_bytes(), "application/json")
        .await?;
    let size = i64::try_from(stored.size).map_err(Error::corrupt)?;
    Ok((stored.id.as_str().to_owned(), size))
}

/// Clones all visible entries of `source` into `dest`, preserving order, blob
/// references, spilled payload references, and full-text search index entries.
/// Returns a map from source `EntryId` to newly allocated destination
/// `EntryId`.
#[expect(
    clippy::too_many_lines,
    reason = "cloning a thread walks its entries in order, copying ids, payloads, blob refs, and search text"
)]
/// Copies `source`'s entries into `dest`, a thread this transaction creates.
/// No one can watch `dest` before it commits, so the copies mark nothing.
pub(in crate::workspace) async fn clone_entries(
    db: &mut SqliteConnection,
    source: ThreadId,
    dest: ThreadId,
    session_id: Option<&str>,
    blobs: &BlobStore,
) -> Result<HashMap<EntryId, EntryId>, Error> {
    let source_key = source.stored();
    let dest_key = dest.stored();
    let rows = sqlx::query!(
        "SELECT seq, id, tool_session, data, rev, kind, tool_call, payload_blob, payload_bytes
         FROM entries
         WHERE thread = ?1 AND kind <> 'tool_update'
         ORDER BY id ASC",
        source_key,
    )
    .fetch_all(&mut *db)
    .await?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let old_id = EntryId::from_stored(&row.id)?;
        let new_id = EntryId::new();
        let new_key = new_id.stored();
        let tool_session = row.tool_session.as_ref().and(session_id);
        let (data, spilled_compaction) = clone_entry_data(row.data, &map)?;
        let (payload_blob, payload_bytes) = match (&row.payload_blob, row.payload_bytes) {
            (Some(blob), Some(bytes)) if spilled_compaction => {
                let (blob, bytes) =
                    rewrite_compaction_payload(db, blobs, blob, bytes, &map).await?;
                (Some(blob), Some(bytes))
            }
            (Some(blob), Some(bytes)) => (Some(blob.clone()), Some(bytes)),
            (None, None) => (None, None),
            _ => {
                return Err(Error::corrupt(
                    "incomplete transcript payload reference while cloning",
                ));
            }
        };
        let new_seq = sqlx::query_scalar!(
            "INSERT INTO entries (id, thread, tool_session, data, rev, kind, tool_call,
                payload_blob, payload_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             RETURNING seq AS \"seq!: i64\"",
            new_key,
            dest_key,
            tool_session,
            data,
            row.rev,
            row.kind,
            row.tool_call,
            payload_blob,
            payload_bytes,
        )
        .fetch_one(&mut *db)
        .await?;
        sqlx::query!(
            "INSERT OR IGNORE INTO blob_refs (owner_kind, owner_id, digest)
             SELECT owner_kind, ?2, digest FROM blob_refs
             WHERE owner_kind = 'entry' AND owner_id = ?1",
            row.id,
            new_key,
        )
        .execute(&mut *db)
        .await?;
        if let Some(blob) = &payload_blob {
            sqlx::query!(
                "INSERT OR IGNORE INTO blob_refs (owner_kind, owner_id, digest)
                 VALUES ('payload', ?1, ?2)",
                new_key,
                blob,
            )
            .execute(&mut *db)
            .await?;
        }
        if let Some(text) = sqlx::query_scalar!(
            "SELECT text AS \"text!: String\" FROM search_entries WHERE rowid = ?1",
            row.seq,
        )
        .fetch_optional(&mut *db)
        .await?
        {
            index(db, new_seq, &text).await?;
        }
        map.insert(old_id, new_id);
    }
    Ok(map)
}

/// One stored entry: its inline encoding, where its full payload lives, and
/// its revision.
pub(super) struct EntryPayload {
    pub(super) data: String,
    pub(super) blob: Option<BlobDigest>,
    pub(super) size: Option<u64>,
    pub(super) rev: u64,
}

impl EntryPayload {
    pub(super) fn open(&self, blobs: &BlobStore) -> Result<Option<BlobFile>, Error> {
        self.blob
            .as_ref()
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
                entry_store::decode(&bytes)
            }
            (None, None) => entry_store::decode(self.data.as_bytes()),
            _ => Err(Error::corrupt("incomplete transcript payload reference")),
        }
    }
}

pub(super) async fn entry_payload(
    db: &mut SqliteConnection,
    thread: ThreadId,
    entry: EntryId,
) -> Result<(EntryPayload, Vec<viz_protocol::EntryReaction>), Error> {
    let entry_key = entry.stored();
    let thread_key = thread.stored();
    let row = sqlx::query!(
        "SELECT data, payload_blob, payload_bytes, rev, reactions AS \"reactions!: String\" FROM entry_history
         WHERE id = ?1 AND thread = ?2",
        entry_key,
        thread_key,
    )
    .fetch_optional(db)
    .await?
    .ok_or_else(|| Error::not_found(format!("no entry {entry} in thread {thread}")))?;
    Ok((
        EntryPayload {
            data: row.data,
            blob: row
                .payload_blob
                .map(BlobDigest::try_from)
                .transpose()
                .map_err(Error::corrupt)?,
            size: row
                .payload_bytes
                .map(|size| u64::try_from(size).map_err(Error::corrupt))
                .transpose()?,
            rev: row.rev.cast_unsigned(),
        },
        serde_json::from_str(&row.reactions).map_err(Error::corrupt)?,
    ))
}

/// One transcript output, staged and ready to commit with
/// [`Publication::publish`].
pub(in crate::workspace) struct Publication {
    target: Destination,
    prepared: PreparedEntry,
}

enum Destination {
    Entry(Box<NewEntry>),
    Revision(EntryId),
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
    /// The staged publications, in output order.
    pub(in crate::workspace) fn finish(self) -> Vec<Publication> {
        self.staged
    }

    /// Stages one output.
    #[expect(
        clippy::too_many_lines,
        reason = "pushing an entry indexes tools and stages its payload"
    )]
    pub(in crate::workspace) async fn push(
        &mut self,
        workspace: &Workspace,
        thread: ThreadId,
        session: &str,
        output: Output,
    ) -> Result<(), Error> {
        let blobs = &workspace.blobs;
        let report = match output {
            Output::Entry(entry) => return self.push_entry(blobs, *entry).await,
            Output::ToolPatch(report) => report,
        };
        if !self.tools.contains_key(&report.id)
            && let Some(target) = stored_tool(workspace, thread, session, &report.id).await?
        {
            self.tools.insert(report.id.clone(), target);
        }
        match self.tools.get_mut(&report.id) {
            Some(Target::Pending(index)) => {
                let index = *index;
                let Publication {
                    target: Destination::Entry(original),
                    prepared,
                } = &mut self.staged[index]
                else {
                    return Err(Error::corrupt(
                        "a pending tool target is not a staged entry",
                    ));
                };
                let NewEntry::Transcript(TranscriptEntry {
                    body: Body::Tool(record),
                    ..
                }) = original.as_mut()
                else {
                    return Err(Error::corrupt("a pending tool target is not a tool"));
                };
                let updated = report.apply((**record).clone());
                if updated != **record {
                    **record = updated;
                    *prepared = PreparedEntry::stage(blobs, original).await?;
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
                let mut prepared =
                    PreparedEntry::stage(blobs, &NewEntry::Transcript(original.clone())).await?;
                prepared.search_text = title;
                self.staged.push(Publication {
                    target: Destination::Revision(*prior),
                    prepared,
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
        let data = Box::new(NewEntry::Transcript(entry));
        let prepared = PreparedEntry::stage(blobs, &data).await?;
        self.staged.push(Publication {
            target: Destination::Entry(data),
            prepared,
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
            let thread_key = thread.stored();
            let session_value = session;
            let call_value = call;
            let prior = sqlx::query!(
                "SELECT id, data, payload_blob, payload_bytes, rev FROM entries
                 WHERE thread = ?1 AND tool_session = ?2 AND tool_call = ?3
                 ORDER BY id DESC LIMIT 1",
                thread_key,
                session_value,
                call_value,
            )
            .fetch_optional(&mut *db)
            .await?;
            prior
                .map(|row| {
                    let payload = EntryPayload {
                        data: row.data,
                        blob: row
                            .payload_blob
                            .map(BlobDigest::try_from)
                            .transpose()
                            .map_err(Error::corrupt)?,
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
        NewEntry::Transcript(_)
        | NewEntry::Prompt { .. }
        | NewEntry::ToolUpdate { .. }
        | NewEntry::Run(_)
        | NewEntry::Continued
        | NewEntry::Resumed
        | NewEntry::TaskResult { .. }
        | NewEntry::Reply { .. } => None,
    })
}

impl Publication {
    pub(in crate::workspace) async fn publish(
        self,
        tx: &mut Tx,
        thread: ThreadId,
        session: &str,
    ) -> Result<(), Error> {
        let prepared = self.prepared;
        let id = match self.target {
            Destination::Revision(id) => id,
            Destination::Entry(entry) => {
                // Resolve on the writer: a checkpoint and its completion can
                // arrive together when the outbox retries a batch.
                let prior = if let NewEntry::Transcript(TranscriptEntry {
                    key,
                    body: Body::Text(_),
                    ..
                }) = entry.as_ref()
                {
                    let thread_key = thread.stored();
                    sqlx::query!(
                        "SELECT id, data FROM entries
                         WHERE thread = ?1 AND json_extract(data, '$.transcript.key') = ?2
                           AND json_type(data, '$.transcript.body.text') IS NOT NULL",
                        thread_key,
                        key,
                    )
                    .fetch_optional(&mut **tx)
                    .await?
                } else {
                    None
                };
                let Some(row) = prior else {
                    prepared.insert(tx, thread, Some(session)).await?;
                    return Ok(());
                };
                if row.data == prepared.data {
                    return Ok(());
                }
                EntryId::from_stored(&row.id)?
            }
        };
        let blob_value = prepared.payload_id();
        let bytes_value = prepared.payload_bytes();
        let id_key = id.stored();
        let prepared_data = prepared.data.as_str();
        let seq = sqlx::query_scalar!(
            "UPDATE entries SET data = ?2, payload_blob = ?3, payload_bytes = ?4,
                    rev = rev + 1
                 WHERE id = ?1 RETURNING seq AS \"seq!: i64\"",
            id_key,
            prepared_data,
            blob_value,
            bytes_value,
        )
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| Error::corrupt("missing transcript entry"))?;
        tx.dirty.entry(id);
        prepared.name_blobs(tx, id).await?;
        if let Some(text) = &prepared.search_text {
            sqlx::query!("DELETE FROM search_entries WHERE rowid = ?1", seq)
                .execute(&mut **tx)
                .await?;
            index(tx, seq, text).await?;
        }
        Ok(())
    }
}

fn indexed_text(data: &NewEntry) -> Option<&str> {
    Some(match data {
        NewEntry::Prompt { prompt, .. } => &prompt.text,
        NewEntry::TaskResult { text, .. } | NewEntry::Reply { text, .. } => text,
        NewEntry::Transcript(entry) => match &entry.body {
            Body::Text(segment) | Body::Thought(segment) => &segment.text,
            Body::Tool(tool) => &tool.title,
            Body::Compaction(compaction) => &compaction.summary,
            Body::SessionMessage(message) => &message.text,
            Body::Plan(_) | Body::Media(_) => return None,
        },
        NewEntry::ToolUpdate { .. }
        | NewEntry::Run(_)
        | NewEntry::Continued
        | NewEntry::Resumed => return None,
    })
}

/// Indexes an entry's text under the entry's rowid, which search joins back
/// to `entries`.
async fn index(db: &mut SqliteConnection, rowid: i64, text: &str) -> Result<(), Error> {
    if !text.trim().is_empty() {
        let rowid_value = rowid;
        let sanitized_text = text.replace(['\0', '\u{1}', '\u{2}'], " ");
        sqlx::query!(
            "INSERT INTO search_entries (rowid, text) VALUES (?1, ?2)",
            rowid_value,
            sanitized_text,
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

/// An entry row, before its stored encoding is decoded.
#[derive(Debug, sqlx::FromRow)]
struct SizedRow {
    id: Vec<u8>,
    data: String,
    payload_bytes: Option<i64>,
    rev: i64,
    reactions: String,
}

impl SizedRow {
    /// The entry, with the wire size of its inline data.
    fn into_entry(self) -> Result<(Entry, u64), Error> {
        let id = EntryId::from_stored(&self.id)?;
        let data = entry_store::decode(self.data.as_bytes())?;
        let wire = u64::try_from(serialized_len(&data)).map_err(Error::corrupt)?;
        Ok((
            Entry {
                id,
                reactions: serde_json::from_str(&self.reactions).map_err(Error::corrupt)?,
                rev: self.rev.cast_unsigned(),
                full: self
                    .payload_bytes
                    .map(|size| u64::try_from(size).map_err(Error::corrupt))
                    .transpose()?,
                data,
            },
            wire,
        ))
    }
}

/// The entries a seed may tell: those after `after` and before `before`,
/// each bound open when absent.
#[derive(Debug, Clone, Copy)]
pub(in crate::workspace) struct Span {
    pub(in crate::workspace) after: Option<EntryId>,
    pub(in crate::workspace) before: Option<EntryId>,
}

/// A seed of `thread`'s history within `span`, under `header`, read back a
/// page at a time from its newest entry until it is full.
pub(in crate::workspace) async fn seed(
    db: &mut SqliteConnection,
    thread: ThreadId,
    span: Span,
    header: &str,
) -> Result<Option<Seed>, Error> {
    const PAGE: usize = 64;
    let mut builder = Seed::builder(header, Seed::MAX_BYTES);
    let mut anchor = span.before;
    loop {
        let page = visible(&mut *db, thread, anchor, Direction::Back, false, PAGE).await?;
        let full = page.len() < PAGE;
        for (entry, _) in page {
            if span.after.is_some_and(|after| entry.id <= after) {
                return Ok(builder.finish());
            }
            anchor = Some(entry.id);
            if !builder.push(entry) {
                return Ok(builder.finish());
            }
        }
        if full {
            return Ok(builder.finish());
        }
    }
}

/// Reads up to `limit` visible entries next to `anchor` (exclusive when
/// reading back, inclusive when `inclusive`), with each entry's stored size.
///
/// The comparison and order are a closed pair chosen by the direction; the
/// projection is the same constant query.
#[expect(
    clippy::too_many_arguments,
    reason = "visibility applies turn boundaries, limit, and budget"
)]
async fn visible(
    db: &mut SqliteConnection,
    thread: ThreadId,
    anchor: Option<EntryId>,
    direction: Direction,
    inclusive: bool,
    limit: usize,
) -> Result<Vec<(Entry, u64)>, Error> {
    let sql: &'static str = match (direction, inclusive) {
        (Direction::Back, false) => {
            "SELECT id, data, payload_bytes, rev, reactions FROM entry_history
             WHERE thread = ?1 AND kind <> 'tool_update' AND (?2 IS NULL OR id < ?2)
             ORDER BY id DESC LIMIT ?3"
        }
        (Direction::Back, true) => {
            "SELECT id, data, payload_bytes, rev, reactions FROM entry_history
             WHERE thread = ?1 AND kind <> 'tool_update' AND (?2 IS NULL OR id <= ?2)
             ORDER BY id DESC LIMIT ?3"
        }
        (Direction::Forward, false) => {
            "SELECT id, data, payload_bytes, rev, reactions FROM entry_history
             WHERE thread = ?1 AND kind <> 'tool_update' AND (?2 IS NULL OR id > ?2)
             ORDER BY id ASC LIMIT ?3"
        }
        (Direction::Forward, true) => {
            "SELECT id, data, payload_bytes, rev, reactions FROM entry_history
             WHERE thread = ?1 AND kind <> 'tool_update' AND (?2 IS NULL OR id >= ?2)
             ORDER BY id ASC LIMIT ?3"
        }
    };
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = sqlx::query_as::<_, SizedRow>(sql)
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
    let id_key = id.stored();
    let row = sqlx::query!(
        "SELECT id, data, payload_bytes, rev, thread, reactions AS \"reactions!: String\" FROM entry_history
         WHERE id = ?1 AND kind != 'tool_update'",
        id_key,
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
        reactions: row.reactions,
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

#[expect(
    clippy::too_many_lines,
    reason = "the window expands forward and backward within the wire budget"
)]
async fn page_around(
    db: &mut SqliteConnection,
    thread: ThreadId,
    target: EntryId,
    limit: usize,
    budget: usize,
) -> Result<EntryPage, Error> {
    let thread_key = thread.stored();
    let target_key = target.stored();
    let turn_start: Option<Vec<u8>> = sqlx::query_scalar!(
        "SELECT id FROM entries
         WHERE thread = ?1 AND id <= ?2
           AND kind IN ('prompt', 'continued', 'resumed', 'task_result')
         ORDER BY id DESC LIMIT 1",
        thread_key,
        target_key,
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
    // Re-project unconditionally so the stored preview obeys the current wire
    // budget.
    preview(entry, stored_bytes)
}

pub(crate) async fn search(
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
    let Ok(limit) = i64::try_from(limit) else {
        return Err(Error::invalid("search limit exceeds SQLite range"));
    };
    let terms_value = terms;
    let limit_value = limit;
    let rows = sqlx::query!(
        "SELECT e.thread, e.id,
                COALESCE(snippet(search_entries, 0, char(1), char(2), '…', 32), '')
                    AS \"snippet!: String\"
         FROM search_entries AS s JOIN entries AS e ON e.rowid = s.rowid
         WHERE search_entries MATCH ?1 ORDER BY bm25(search_entries), e.id DESC LIMIT ?2",
        terms_value,
        limit_value,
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

const ENTRY_BUDGET: usize = limits::ENTRY_WIRE_BUDGET;
const TEXT_CAP: usize = limits::TOOL_TEXT_WIRE_BYTES;
const DIFF_CONTEXT_LINES: usize = 3;
const DIFF_TEXT_CAP: usize = TEXT_CAP * 2;

/// The exact encoded byte length of `value` on the wire, without allocating
/// its encoding.
pub(in crate::workspace) fn serialized_len(value: &impl Serialize) -> usize {
    viz_protocol::encoded_len(value).unwrap_or_else(|error| {
        tracing::debug!(%error, "measuring an encoded value");
        usize::MAX
    })
}

fn fits(value: &impl Serialize, budget: usize) -> bool {
    serialized_len(value) <= budget
}

/// Projects `entry` for control-plane wire delivery without ever emitting an
/// omitted placeholder, setting `entry.full = Some(stored_bytes)` whenever
/// user-visible content was shortened. Returns the projected JSON byte length,
/// which never exceeds [`limits::ENTRY_WIRE_BUDGET`].
///
/// Re-applies the wire projection to a stored entry so its serialized size
/// always stays within the wire budget.
pub(in crate::workspace) fn preview(entry: &mut Entry, stored_bytes: u64) -> usize {
    let previous_full = entry.full;
    // Reserve the wrapper and the `full` marker before shrinking the body, so
    // the serialized entry, not just its data, respects the budget.
    if entry.full.is_none() {
        entry.full = Some(stored_bytes);
    }
    let wrapper = serialized_len(entry).saturating_sub(serialized_len(&entry.data));
    let budget = ENTRY_BUDGET.saturating_sub(wrapper);
    let changed = project_data(&mut entry.data, budget);
    entry.full = if changed {
        previous_full.or(Some(stored_bytes))
    } else {
        previous_full
    };
    debug_assert!(
        fits(entry, ENTRY_BUDGET),
        "entry projection exceeded {ENTRY_BUDGET} bytes"
    );
    serialized_len(entry)
}

/// Applies the typed projection to an entry body. Kind-specific trimming
/// keeps the useful shape; an entry that still does not fit falls back to the
/// smallest shape that preserves its identity and hydration path.
pub(super) fn project_data(data: &mut EntryData, budget: usize) -> bool {
    let changed = typed_preview(data, budget);
    if fits(data, budget) {
        return changed;
    }
    let minimal = minimal_data(data);
    if fits(&minimal, budget) {
        *data = minimal;
        return true;
    }
    changed
}

fn typed_preview(data: &mut EntryData, budget: usize) -> bool {
    let over = !fits(data, budget);
    match data {
        EntryData::Transcript(segment) => project_transcript(segment, budget),
        EntryData::ToolUpdate { record, .. } => tool_preview(record, budget),
        EntryData::Prompt { prompt, .. } => {
            if !over {
                return false;
            }
            let mut text = prompt.display_text();
            truncate_head(&mut text, TEXT_CAP);
            *prompt = viz_protocol::Prompt::new(text);
            true
        }
        EntryData::TaskResult { text, outcome, .. } => {
            if !over {
                return false;
            }
            truncate_head(text, TEXT_CAP);
            if let Some(outcome) = outcome {
                truncate_head(&mut outcome.title, TEXT_CAP);
                truncate_head(&mut outcome.environment, TEXT_CAP);
            }
            true
        }
        EntryData::Run(end) => {
            if !over {
                return false;
            }
            if let Some(error) = &mut end.error {
                truncate_head(error, TEXT_CAP);
            }
            if let Some(answer) = &mut end.answer {
                truncate_head(answer, TEXT_CAP);
            }
            true
        }
        EntryData::Reply { quote, text, .. } => {
            if !over {
                return false;
            }
            truncate_head(quote, TEXT_CAP);
            truncate_head(text, TEXT_CAP);
            true
        }
        EntryData::Continued | EntryData::Resumed => false,
    }
}

fn minimal_data(data: &EntryData) -> EntryData {
    match data {
        EntryData::Prompt { cause, .. } => EntryData::Prompt {
            prompt: viz_protocol::Prompt::new(String::new()),
            cause: cause.clone(),
        },
        EntryData::Transcript(segment) => EntryData::Transcript(minimal_segment(segment)),
        EntryData::ToolUpdate { entry, record } => EntryData::ToolUpdate {
            entry: *entry,
            record: Box::new(minimal_tool(record)),
        },
        EntryData::Run(end) => EntryData::Run(viz_protocol::RunEnd {
            stop_reason: end.stop_reason.clone(),
            error: None,
            failure: end.failure.clone(),
            answer: None,
            usage: None,
        }),
        EntryData::Continued => EntryData::Continued,
        EntryData::Resumed => EntryData::Resumed,
        EntryData::TaskResult { thread, .. } => EntryData::TaskResult {
            thread: *thread,
            text: String::new(),
            outcome: None,
        },
        EntryData::Reply { to, .. } => EntryData::Reply {
            to: *to,
            quote: String::new(),
            text: String::new(),
        },
    }
}

fn minimal_segment(segment: &TranscriptEntry) -> TranscriptEntry {
    TranscriptEntry {
        key: truncate_owned(&segment.key, 256),
        order: segment.order,
        body: minimal_body(&segment.body),
    }
}

fn minimal_body(body: &Body) -> Body {
    match body {
        Body::Text(segment) | Body::Thought(segment) => {
            let segment = Segment {
                text: String::new(),
                message: truncate_owned(&segment.message, 256),
                started_at: segment.started_at,
                ended_at: segment.ended_at,
            };
            if matches!(body, Body::Text(_)) {
                Body::Text(segment)
            } else {
                Body::Thought(segment)
            }
        }
        Body::Media(media) => Body::Media(Box::new(Media {
            block: ContentBlock {
                kind: media.block.kind,
                payload: Value::Object(serde_json::Map::new()).into(),
            },
            blob: media.blob.as_ref().map(|blob| viz_protocol::MediaBlob {
                id: blob.id.clone(),
                mime: truncate_owned(&blob.mime, 256),
                size: blob.size,
            }),
            source: media.source,
            at: media.at,
        })),
        Body::Tool(tool) => Body::Tool(Box::new(minimal_tool(tool))),
        Body::Plan(plan) => Body::Plan(Plan {
            id: plan.id.as_deref().map(|id| truncate_owned(id, 256)),
            at: plan.at,
            content: match &plan.content {
                PlanContent::Items { .. } => PlanContent::Items {
                    entries: Vec::new(),
                },
                PlanContent::Markdown { path, .. } => PlanContent::Markdown {
                    text: String::new(),
                    path: path.as_deref().map(|path| truncate_owned(path, 256)),
                },
                PlanContent::Removed => PlanContent::Removed,
            },
        }),
        Body::Compaction(compaction) => Body::Compaction(Compaction {
            id: truncate_owned(&compaction.id, 256),
            status: compaction.status,
            summary: String::new(),
            covered_through: compaction.covered_through,
            error: None,
            tokens_before: compaction.tokens_before,
            tokens_after: compaction.tokens_after,
            started_at: compaction.started_at,
            ended_at: compaction.ended_at,
        }),
        Body::SessionMessage(message) => Body::SessionMessage(minimal_session_message(message)),
    }
}

fn minimal_session_message(message: &SessionMessageRecord) -> SessionMessageRecord {
    SessionMessageRecord {
        id: truncate_owned(&message.id, 256),
        sender_session_id: message
            .sender_session_id
            .as_deref()
            .map(|id| truncate_owned(id, 256)),
        recipient_session_id: message
            .recipient_session_id
            .as_deref()
            .map(|id| truncate_owned(id, 256)),
        text: String::new(),
    }
}

fn minimal_tool(record: &ToolCall) -> ToolCall {
    let mut minimal = ToolCall::new(truncate_owned(&record.id, 256));
    minimal.title = truncate_owned(&record.title, 256);
    minimal.name = record.name.as_deref().map(|name| truncate_owned(name, 256));
    minimal.kind = record.kind.as_deref().map(|kind| truncate_owned(kind, 256));
    minimal.status = record.status;
    minimal.started_at = record.started_at;
    minimal.ended_at = record.ended_at;
    minimal.exit = record.exit.as_ref().map(|exit| viz_protocol::Exit {
        code: exit.code,
        signal: exit
            .signal
            .as_deref()
            .map(|signal| truncate_owned(signal, 256)),
    });
    minimal
}

pub(in crate::workspace) fn truncate_owned(text: &str, cap: usize) -> String {
    let mut text = text.to_owned();
    truncate_head(&mut text, cap);
    text
}

/// Projects an in-progress live turn for streaming watchers in place.
pub(in crate::workspace) fn live_preview(mut live: LiveTurn) -> LiveTurn {
    for entry in &mut live.entries {
        project_transcript(entry, ENTRY_BUDGET);
    }
    // Entries are in start order, and the newest ones are what a live watcher
    // is waiting for, so keep the longest suffix that fits. A dropped prefix
    // reaches clients as `LiveDelta::remove`.
    let mut budget = limits::FIRST_PAGE_WIRE_BYTES;
    let mut kept = 0;
    for entry in live.entries.iter().rev() {
        let bytes = serialized_len(entry).saturating_add(1);
        if bytes > budget {
            break;
        }
        budget -= bytes;
        kept += 1;
    }
    live.entries.drain(..live.entries.len() - kept);
    live
}

fn project_transcript(entry: &mut TranscriptEntry, budget: usize) -> bool {
    let mut changed = truncate_head(&mut entry.key, 256);
    if let Body::Text(segment) | Body::Thought(segment) = &mut entry.body {
        changed |= truncate_head(&mut segment.message, 256);
    }
    let wrapper = serialized_len(&*entry).saturating_sub(serialized_len(&entry.body));
    let body_budget = budget.saturating_sub(wrapper);
    let over = !fits(entry, budget);
    let changed = changed
        | match &mut entry.body {
            Body::Text(segment) | Body::Thought(segment) => {
                if over {
                    truncate_head(&mut segment.text, TEXT_CAP)
                } else {
                    false
                }
            }
            Body::Tool(tool) => tool_preview(tool, body_budget),
            Body::Plan(plan) => plan_preview(plan, body_budget),
            Body::Compaction(compaction) => compaction_preview(compaction, body_budget),
            Body::Media(media) => media_preview(media, body_budget),
            Body::SessionMessage(message) => session_message_preview(message, body_budget),
        };
    if fits(entry, budget) {
        return changed;
    }
    let minimal = minimal_segment(entry);
    if fits(&minimal, budget) {
        *entry = minimal;
        return true;
    }
    changed
}

fn plan_preview(plan: &mut Plan, budget: usize) -> bool {
    if fits(plan, budget) {
        return false;
    }
    let mut changed = plan.id.as_mut().is_some_and(|id| truncate_head(id, 256));
    let content_wrapper = match &plan.content {
        PlanContent::Items { entries } => {
            serialized_len(&*plan).saturating_sub(serialized_len(entries))
        }
        PlanContent::Markdown { .. } | PlanContent::Removed => 0,
    };
    match &mut plan.content {
        PlanContent::Removed => {}
        PlanContent::Markdown { text, path } => {
            changed |= truncate_head(text, TEXT_CAP);
            changed |= path.as_mut().is_some_and(|path| truncate_head(path, 256));
        }
        PlanContent::Items { entries } => {
            for entry in &mut *entries {
                changed |= truncate_head(&mut entry.content, TEXT_CAP);
            }
            let original = entries.len();
            let content_budget = budget.saturating_sub(content_wrapper);
            while entries.len() > 1 && serialized_len(&*entries) > content_budget {
                entries.pop();
            }
            changed |= entries.len() != original;
        }
    }
    changed
}

fn compaction_preview(compaction: &mut Compaction, budget: usize) -> bool {
    if fits(compaction, budget) {
        return false;
    }
    truncate_head(&mut compaction.id, 256)
        | truncate_head(&mut compaction.summary, TEXT_CAP)
        | compaction
            .error
            .as_mut()
            .is_some_and(|error| truncate_head(error, TEXT_CAP))
}

fn session_message_preview(message: &mut SessionMessageRecord, budget: usize) -> bool {
    if fits(message, budget) {
        return false;
    }
    truncate_head(&mut message.id, 256)
        | message
            .sender_session_id
            .as_mut()
            .is_some_and(|id| truncate_head(id, 256))
        | message
            .recipient_session_id
            .as_mut()
            .is_some_and(|id| truncate_head(id, 256))
        | truncate_head(&mut message.text, TEXT_CAP)
}

fn media_preview(media: &mut Media, budget: usize) -> bool {
    if fits(media, budget) {
        return false;
    }
    let mut changed = cap_json_strings(&mut media.block.payload, TEXT_CAP);
    if let Some(blob) = &mut media.blob {
        changed |= truncate_head(&mut blob.mime, 256);
    }
    changed
}

#[expect(
    clippy::too_many_lines,
    reason = "tool preview trims fields in a fixed order to preserve shape"
)]
fn tool_preview(tool: &mut ToolCall, budget: usize) -> bool {
    let mut changed = false;
    changed |= truncate_head(&mut tool.id, 256);
    changed |= truncate_head(&mut tool.title, 256);
    changed |= tool
        .name
        .as_mut()
        .is_some_and(|name| truncate_head(name, 256));
    changed |= tool
        .kind
        .as_mut()
        .is_some_and(|kind| truncate_head(kind, 256));
    if tool.meta.take().is_some() {
        changed = true;
    }
    changed |= tool
        .arguments
        .as_mut()
        .is_some_and(|arguments| truncate_head(arguments, TEXT_CAP));

    let settled = tool.status.is_settled();
    changed |= tool
        .display_output
        .as_mut()
        .is_some_and(|text| trim_for_status(text, TEXT_CAP, settled));
    if tool.raw_output.take().is_some() {
        changed = true;
    }
    if tool
        .raw_input
        .as_ref()
        .is_some_and(|raw| !fits(raw, TEXT_CAP))
    {
        let mut preview = tool.input_text().unwrap_or_default();
        truncate_head(&mut preview, TEXT_CAP);
        tool.raw_input = Some(Value::String(preview).into());
        changed = true;
    }

    changed |= targets_preview(&mut tool.locations);
    changed |= payload_preview(&mut tool.payload);
    if let Some(review) = &mut tool.review {
        for text in [
            &mut review.target,
            &mut review.action,
            &mut review.verdict,
            &mut review.risk,
            &mut review.authorization,
            &mut review.rationale,
        ] {
            changed |= text.as_mut().is_some_and(|text| truncate_head(text, 1024));
        }
    }
    if let Some(exit) = &mut tool.exit {
        changed |= exit
            .signal
            .as_mut()
            .is_some_and(|signal| truncate_head(signal, 256));
    }

    for content in &mut tool.content {
        changed |= match content {
            ToolContent::Diff(diff) => trim_diff(diff),
            ToolContent::Block(block) => {
                if block.kind == ContentKind::Text
                    && let Some(Value::String(text)) = block.payload.get_mut("text")
                {
                    trim_for_status(text, TEXT_CAP, settled)
                } else {
                    cap_json_strings(&mut block.payload, TEXT_CAP)
                }
            }
            ToolContent::Terminal(id) => truncate_head(id, 256),
            ToolContent::Session { session_id } => truncate_head(session_id, 256),
        };
    }
    for terminal in &mut tool.terminals {
        changed |= truncate_head(&mut terminal.id, 256);
        changed |= trim_for_status(&mut terminal.output, TEXT_CAP, settled);
    }

    let original = tool.content.len();
    while !fits(tool, budget) && !tool.content.is_empty() {
        tool.content.pop();
    }
    changed |= tool.content.len() != original;
    let original = tool.terminals.len();
    while !fits(tool, budget) && !tool.terminals.is_empty() {
        tool.terminals.pop();
    }
    changed | (tool.terminals.len() != original)
}

fn payload_preview(payload: &mut viz_protocol::ToolPayload) -> bool {
    use viz_protocol::ToolPayload;
    match payload {
        ToolPayload::Execute { command, .. } => command
            .as_mut()
            .is_some_and(|command| truncate_head(command, TEXT_CAP)),
        ToolPayload::Read { targets } | ToolPayload::Edit { targets, .. } => {
            targets_preview(targets)
        }
        ToolPayload::Search { query, matches } => {
            query
                .as_mut()
                .is_some_and(|query| truncate_head(query, TEXT_CAP))
                | matches_preview(matches)
        }
        ToolPayload::Fetch { url, matches } => {
            url.as_mut().is_some_and(|url| truncate_head(url, 1024)) | matches_preview(matches)
        }
        ToolPayload::Mcp { summary } | ToolPayload::Other { summary } => summary
            .as_mut()
            .is_some_and(|summary| truncate_head(summary, TEXT_CAP)),
    }
}

fn targets_preview(targets: &mut Vec<viz_protocol::FileTarget>) -> bool {
    let mut changed = false;
    for target in &mut *targets {
        changed |= truncate_head(&mut target.path, 1024);
    }
    let original = targets.len();
    targets.truncate(64);
    changed | (targets.len() != original)
}

fn matches_preview(matches: &mut Vec<viz_protocol::SearchMatch>) -> bool {
    use viz_protocol::SearchMatch;
    let mut changed = false;
    for matched in &mut *matches {
        changed |= match matched {
            SearchMatch::File { target, snippet } => {
                truncate_head(&mut target.path, 1024) | truncate_head(snippet, TEXT_CAP)
            }
            SearchMatch::Web { url, snippet } => {
                truncate_head(url, 1024) | truncate_head(snippet, TEXT_CAP)
            }
        };
    }
    let original = matches.len();
    matches.truncate(64);
    changed | (matches.len() != original)
}

/// Caps strings inside an ACP block payload, whose extension fields are not
/// typed by viz. Structural shape is preserved so clients can still render it.
fn cap_json_strings(value: &mut Value, limit: usize) -> bool {
    match value {
        Value::String(text) => truncate_head(text, limit),
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= cap_json_strings(item, limit);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for item in map.values_mut() {
                changed |= cap_json_strings(item, limit);
            }
            changed
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Trims a [`ToolDiff`] to its changed line span plus [`DIFF_CONTEXT_LINES`]
/// of surrounding context, setting [`ToolDiff::skip`] to the number of leading
/// unchanged lines removed so line numbers and diff stats stay exact.
///
/// Returns `true` only when the changed region itself still had to be
/// truncated past [`DIFF_TEXT_CAP`].
fn trim_diff(diff: &mut ToolDiff) -> bool {
    if let Some(old) = diff.old_text.as_deref() {
        let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
        let new_lines: Vec<&str> = diff.new_text.split_inclusive('\n').collect();
        let mut prefix = 0usize;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < old_lines.len().saturating_sub(prefix)
            && suffix < new_lines.len().saturating_sub(prefix)
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let start = prefix.saturating_sub(DIFF_CONTEXT_LINES);
        let old_end = (old_lines.len() - suffix + DIFF_CONTEXT_LINES).min(old_lines.len());
        let new_end = (new_lines.len() - suffix + DIFF_CONTEXT_LINES).min(new_lines.len());
        if start > 0 || old_end < old_lines.len() || new_end < new_lines.len() {
            let trimmed_old = old_lines[start..old_end].concat();
            let trimmed_new = new_lines[start..new_end].concat();
            diff.old_text = Some(trimmed_old);
            diff.new_text = trimmed_new;
            diff.skip = diff
                .skip
                .saturating_add(u32::try_from(start).unwrap_or(u32::MAX));
        }
    }
    let old_clipped = diff
        .old_text
        .as_mut()
        .is_some_and(|old| truncate_head(old, DIFF_TEXT_CAP));
    let new_clipped = truncate_head(&mut diff.new_text, DIFF_TEXT_CAP);
    old_clipped || new_clipped
}

fn trim_for_status(text: &mut String, limit: usize, settled: bool) -> bool {
    if settled {
        truncate_head(text, limit)
    } else {
        truncate_tail(text, limit)
    }
}

fn truncate_head(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    text.truncate(text.floor_char_boundary(limit));
    true
}

fn truncate_tail(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let cut = text.ceil_char_boundary(text.len().saturating_sub(limit));
    text.drain(..cut);
    true
}

/// Reads one entry's full data with its encoded size and revision.
///
/// The entry is decoded from its inline row or, when it spilled, from its
/// payload blob. The encoded size is returned so the caller can reject a value
/// it could not send whole.
pub(in crate::workspace) async fn read_entry(
    workspace: &Workspace,
    thread: ThreadId,
    entry: EntryId,
) -> Result<(viz_protocol::EntryContent, u64), Error> {
    let blobs = workspace.blobs.clone();
    let (stored, file, reactions) = workspace
        .db
        .read(async move |db| {
            let (stored, reactions) = entry_payload(db, thread, entry).await?;
            let file = stored.open(&blobs)?;
            Ok((stored, file, reactions))
        })
        .await?;
    let rev = stored.rev;
    let data = stored.read(file).await?;
    let total = u64::try_from(serialized_len(&data)).map_err(Error::corrupt)?;
    Ok((
        viz_protocol::EntryContent {
            revision: rev,
            data,
            reactions,
        },
        total,
    ))
}

#[cfg(test)]
mod tests {
    use viz_protocol::{
        ContentBlock, ContentKind, EntryData, EntryId, FileTarget, LiveTurn, Location, SearchMatch,
        ToolPayload, TranscriptEntry,
    };

    use super::*;

    fn oversized_tool_entry() -> Entry {
        let mut tool = ToolCall::new("tool-1".to_owned());
        tool.title = "T".repeat(2 * 1024 * 1024);
        tool.locations = vec![FileTarget {
            path: "L".repeat(1024 * 1024),
            location: Location {
                line: None,
                end_line: None,
            },
        }];
        tool.payload = ToolPayload::Search {
            query: Some("query".to_owned()),
            matches: vec![SearchMatch::Web {
                url: "https://example.com".to_owned(),
                snippet: "S".repeat(1024 * 1024),
            }],
        };
        tool.content = vec![ToolContent::Block(Box::new(ContentBlock {
            kind: ContentKind::Text,
            payload: viz_protocol::Json(
                serde_json::json!({"type": "text", "text": "C".repeat(1024 * 1024)}),
            ),
        }))];
        Entry {
            reactions: Vec::new(),
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "tool-key".to_owned(),
                order: 0,
                body: Body::Tool(Box::new(tool)),
            }),
        }
    }

    #[test]
    fn oversized_tool_projection_never_exceeds_the_wire_budget() {
        let mut entry = oversized_tool_entry();
        let size = preview(&mut entry, 4 * 1024 * 1024);
        assert_eq!(size, serialized_len(&entry));
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(4 * 1024 * 1024));
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Tool(tool),
            ..
        }) = &entry.data
        else {
            panic!("expected a tool entry");
        };
        assert_eq!(tool.id, "tool-1");
        assert!(tool.title.len() < 2 * 1024 * 1024);
        assert!(
            tool.locations
                .iter()
                .all(|location| location.path.len() < 1024 * 1024),
            "an oversized location was not bounded"
        );
    }

    #[test]
    fn oversized_tool_content_is_trimmed_with_its_tool() {
        let mut tool = ToolCall::new("tool-1".to_owned());
        tool.title = "Read file".to_owned();
        tool.content = vec![ToolContent::Block(Box::new(ContentBlock {
            kind: ContentKind::Text,
            payload: viz_protocol::Json(
                serde_json::json!({"type": "text", "text": "C".repeat(1024 * 1024)}),
            ),
        }))];
        let mut entry = Entry {
            reactions: Vec::new(),
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "tool-key".to_owned(),
                order: 0,
                body: Body::Tool(Box::new(tool)),
            }),
        };
        let stored = 2 * 1024 * 1024;
        let size = preview(&mut entry, stored);
        assert_eq!(size, serialized_len(&entry));
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(stored));
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Tool(tool),
            ..
        }) = &entry.data
        else {
            panic!("the projection replaced a tool with another body variant");
        };
        assert_eq!(tool.title, "Read file");
        assert_eq!(tool.content.len(), 1);
        let ToolContent::Block(block) = &tool.content[0] else {
            panic!("the projection replaced the tool content block");
        };
        let text = block
            .payload
            .get("text")
            .and_then(Value::as_str)
            .expect("text content");
        assert_eq!(text.len(), TEXT_CAP);
    }

    #[test]
    fn the_entry_wrapper_counts_against_the_wire_budget() {
        let mut entry = Entry {
            reactions: Vec::new(),
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "text-key".to_owned(),
                order: 0,
                body: Body::Text(Segment {
                    text: "x".repeat(ENTRY_BUDGET - 20),
                    message: String::new(),
                    started_at: None,
                    ended_at: None,
                }),
            }),
        };
        assert!(
            serialized_len(&entry) > ENTRY_BUDGET,
            "the fixture did not cross the wrapper boundary"
        );
        let stored = 4 * 1024 * 1024;
        let size = preview(&mut entry, stored);
        assert_eq!(size, serialized_len(&entry));
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(stored));
    }

    #[test]
    fn an_unshrinkable_tool_falls_back_to_a_tool_not_blank_text() {
        let mut tool = ToolCall::new("tool-1".to_owned());
        tool.title = "Read file".to_owned();
        tool.status = viz_protocol::ToolCallStatus::Completed;
        tool.content = vec![ToolContent::Block(Box::new(ContentBlock {
            kind: ContentKind::Other,
            payload: viz_protocol::Json(Value::Object(
                (0..20_000)
                    .map(|index| (format!("k{index}"), Value::from(0)))
                    .collect(),
            )),
        }))];
        let mut entry = Entry {
            reactions: Vec::new(),
            id: EntryId::new(),
            rev: 1,
            full: None,
            data: EntryData::Transcript(TranscriptEntry {
                key: "tool-key".to_owned(),
                order: 0,
                body: Body::Tool(Box::new(tool)),
            }),
        };
        let stored = 4 * 1024 * 1024;
        let size = preview(&mut entry, stored);
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(stored));
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Tool(tool),
            ..
        }) = &entry.data
        else {
            panic!("the fallback replaced a tool with another body variant");
        };
        assert_eq!(tool.id, "tool-1");
        assert_eq!(tool.title, "Read file");
        assert_eq!(tool.status, viz_protocol::ToolCallStatus::Completed);
        assert_eq!(tool.content.len(), 0);
    }

    #[test]
    fn live_preview_keeps_the_newest_entries_that_fit() {
        let entries = (0..16)
            .map(|index| TranscriptEntry {
                key: format!("entry-{index}"),
                order: index,
                body: Body::Text(Segment {
                    text: "x".repeat(120 * 1024),
                    message: format!("message-{index}"),
                    started_at: None,
                    ended_at: None,
                }),
            })
            .collect::<Vec<_>>();
        let newest = entries.last().unwrap().key.clone();
        let live = live_preview(LiveTurn {
            turn: "turn".to_owned(),
            entries,
        });
        assert_eq!(
            live.entries.last().map(|entry| entry.key.as_str()),
            Some(newest.as_str()),
            "the newest entry was dropped from the live preview"
        );
        assert!(
            live.entries.len() < 16,
            "the fixture did not exceed one live page"
        );
        let bytes = live
            .entries
            .iter()
            .map(|entry| serialized_len(entry) + 1)
            .sum::<usize>();
        assert!(
            bytes <= limits::FIRST_PAGE_WIRE_BYTES,
            "the live preview kept {bytes} bytes"
        );
    }

    #[test]
    fn stale_stored_projection_is_still_bounded() {
        let mut entry = oversized_tool_entry();
        entry.full = Some(123);
        entry.data = match entry.data {
            EntryData::Transcript(mut segment) => {
                let Body::Tool(mut tool) = segment.body else {
                    panic!("the oversized fixture is a tool entry");
                };
                tool.title = "T".repeat(2 * 1024 * 1024);
                segment.body = Body::Tool(tool);
                EntryData::Transcript(segment)
            }
            EntryData::Prompt { .. }
            | EntryData::ToolUpdate { .. }
            | EntryData::Run(_)
            | EntryData::Continued
            | EntryData::Resumed
            | EntryData::TaskResult { .. }
            | EntryData::Reply { .. } => panic!("the oversized fixture is a transcript entry"),
        };
        let size = preview(&mut entry, 4 * 1024 * 1024);
        assert!(size <= limits::ENTRY_WIRE_BUDGET, "projected {size} bytes");
        assert_eq!(entry.full, Some(123));
    }
}
