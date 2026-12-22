//! Transcript entries, FTS indexing, paging, and fork copies.

use sqlx::SqliteConnection;
use viz_protocol::{Entry, EntryCursor, EntryData, EntryId, EntryPage, ThreadId, TurnId};

use super::{
    Store, StoreError, parse_thread_id, parse_turn_id,
    text::{remember_attachments, search_text, seed_line},
    turns::TurnRow,
    validated_limit,
};

impl Store {
    /// Inserts or updates an entry by id and keeps the FTS index in sync.
    /// Updating an existing id keeps its original `seq`, `created_at`, and
    /// turn association; its turn association is immutable.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when `id` belongs to another thread,
    /// changes its turn association, or names a turn of another thread, or
    /// another [`StoreError`] on database or encoding failure.
    pub async fn upsert_entry(
        &self,
        thread_id: ThreadId,
        id: EntryId,
        turn_id: Option<TurnId>,
        data: EntryData,
    ) -> Result<Entry, StoreError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let entry = upsert_entry_conn(&mut tx, thread_id, id, turn_id, data).await?;
        tx.commit().await?;
        Ok(entry)
    }

    /// Reads one bounded page of a thread's transcript with its referenced
    /// and entryless turn summaries.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when `limit` is zero or exceeds
    /// [`super::MAX_PAGE_SIZE`], or another [`StoreError`] on database or
    /// decoding failure.
    pub async fn read_entries(
        &self,
        thread_id: ThreadId,
        cursor: EntryCursor,
        limit: u32,
    ) -> Result<EntryPage, StoreError> {
        let limit = validated_limit(limit)?;
        let fetch_limit = i64::from(limit) + 1;
        let mut tx = self.pool.begin().await?;
        let rows = match cursor {
            EntryCursor::Latest => {
                sqlx::query_as!(
                    EntryRow,
                    "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
                     WHERE thread_id = ? ORDER BY seq DESC LIMIT ?",
                    thread_id.as_str(),
                    fetch_limit
                )
                .fetch_all(&mut *tx)
                .await?
            }
            EntryCursor::Before { seq } => {
                sqlx::query_as!(
                    EntryRow,
                    "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
                     WHERE thread_id = ? AND seq < ? ORDER BY seq DESC LIMIT ?",
                    thread_id.as_str(),
                    seq,
                    fetch_limit
                )
                .fetch_all(&mut *tx)
                .await?
            }
            EntryCursor::After { seq } => {
                sqlx::query_as!(
                    EntryRow,
                    "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
                     WHERE thread_id = ? AND seq > ? ORDER BY seq ASC LIMIT ?",
                    thread_id.as_str(),
                    seq,
                    fetch_limit
                )
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let (entries, has_more) = page_entries(rows, cursor, limit)?;
        let turns = fetch_turns_for(&mut tx, &thread_id, cursor, &entries, has_more).await?;
        tx.commit().await?;
        Ok(EntryPage {
            entries,
            turns,
            has_more,
        })
    }

    /// Plain-text transcript seed for a fresh session, skipping `skip` turn.
    /// Excludes thoughts and tool output; includes prompts, answers,
    /// compactions, errors, and task results.
    /// # Errors
    /// Returns [`StoreError`] on database or decoding failure.
    pub async fn transcript_seed(
        &self,
        thread_id: ThreadId,
        skip: Option<&TurnId>,
    ) -> Result<Option<String>, StoreError> {
        let rows = sqlx::query_as!(
            EntryRow,
            "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
             WHERE thread_id = ? ORDER BY seq ASC",
            thread_id.as_str()
        )
        .fetch_all(&self.pool)
        .await?;
        let entries = rows
            .into_iter()
            .map(EntryRow::into_entry)
            .collect::<Result<Vec<_>, _>>()?;
        let lines: Vec<String> = entries
            .iter()
            .filter(|entry| entry.turn_id.as_ref() != skip)
            .filter_map(|entry| seed_line(&entry.data))
            .collect();
        Ok((!lines.is_empty()).then(|| lines.join("\n\n")))
    }
}

pub(super) async fn copy_fork_entries(
    conn: &mut SqliteConnection,
    source: &ThreadId,
    thread_id: &ThreadId,
    up_to_seq: Option<i64>,
) -> Result<(), StoreError> {
    let entries = sqlx::query_as!(
        EntryRow,
        "SELECT seq, id, thread_id, turn_id, data_json, created_at FROM entries
         WHERE thread_id = ? AND (? IS NULL OR seq <= ?) ORDER BY seq ASC",
        source.as_str(),
        up_to_seq,
        up_to_seq
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut attachments = Vec::new();
    for entry in entries {
        let data: EntryData = serde_json::from_str(&entry.data_json)?;
        remember_attachments(&data, &mut attachments);
        let entry_id = EntryId::new();
        let seq = sqlx::query_scalar!(
            "INSERT INTO entries (id, thread_id, turn_id, data_json, created_at)
             VALUES (?, ?, NULL, ?, ?) RETURNING seq",
            entry_id.as_str(),
            thread_id.as_str(),
            &entry.data_json,
            entry.created_at
        )
        .fetch_one(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::Corrupt("entry insert returned no seq".to_owned()))?;
        let text = search_text(&data);
        replace_entry_fts(conn, seq, text.as_deref()).await?;
    }
    for digest in &attachments {
        sqlx::query!(
            "INSERT OR IGNORE INTO attachments (thread_id, digest, mime, name, data)
             SELECT ?, digest, mime, name, data FROM attachments
             WHERE thread_id = ? AND digest = ?",
            thread_id.as_str(),
            source.as_str(),
            digest
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub(super) async fn upsert_entry_conn(
    conn: &mut SqliteConnection,
    thread_id: ThreadId,
    id: EntryId,
    turn_id: Option<TurnId>,
    data: EntryData,
) -> Result<Entry, StoreError> {
    let data_json = serde_json::to_string(&data)?;
    let text = search_text(&data);
    let turn_key = turn_id.as_ref().map(TurnId::as_str);
    let row = sqlx::query_as!(
        EntryStamp,
        "INSERT INTO entries (id, thread_id, turn_id, data_json, created_at)
         SELECT ?, ?, ?, ?, ?
         WHERE ? IS NULL OR EXISTS (
             SELECT 1 FROM turns WHERE id = ? AND thread_id = ?
         )
         ON CONFLICT(id) DO UPDATE SET data_json = excluded.data_json
         WHERE entries.thread_id = excluded.thread_id
           AND entries.turn_id IS excluded.turn_id
         RETURNING seq, created_at",
        id.as_str(),
        thread_id.as_str(),
        turn_key,
        &data_json,
        super::now_ms(),
        turn_key,
        turn_key,
        thread_id.as_str()
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some(stamp) = row else {
        return Err(StoreError::Invalid(format!(
            "entry {id} conflicts with its thread or turn ownership"
        )));
    };
    replace_entry_fts(conn, stamp.seq, text.as_deref()).await?;
    Ok(Entry {
        seq: stamp.seq,
        id,
        thread_id,
        turn_id,
        data,
        created_at: stamp.created_at,
    })
}

async fn replace_entry_fts(
    conn: &mut SqliteConnection,
    seq: i64,
    text: Option<&str>,
) -> Result<(), StoreError> {
    if let Some(text) = text {
        sqlx::query!(
            "INSERT OR REPLACE INTO entries_fts (rowid, text) VALUES (?, ?)",
            seq,
            text
        )
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query!("DELETE FROM entries_fts WHERE rowid = ?", seq)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

fn page_entries(
    rows: Vec<EntryRow>,
    cursor: EntryCursor,
    limit: u32,
) -> Result<(Vec<Entry>, bool), StoreError> {
    let mut entries = rows
        .into_iter()
        .map(EntryRow::into_entry)
        .collect::<Result<Vec<_>, _>>()?;
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let has_more = entries.len() > limit;
    entries.truncate(limit);
    if matches!(cursor, EntryCursor::Latest | EntryCursor::Before { .. }) {
        entries.reverse();
    }
    Ok((entries, has_more))
}

#[expect(
    clippy::too_many_lines,
    reason = "one bounded paging query plan owns bearing, entryless, and trailing turns"
)]
async fn fetch_turns_for(
    conn: &mut SqliteConnection,
    thread_id: &ThreadId,
    cursor: EntryCursor,
    entries: &[Entry],
    has_more: bool,
) -> Result<Vec<viz_protocol::TurnSummary>, StoreError> {
    let max_entry_seq: Option<i64> = sqlx::query_scalar!(
        "SELECT MAX(seq) AS \"seq?: i64\" FROM entries WHERE thread_id = ?",
        thread_id.as_str()
    )
    .fetch_one(&mut *conn)
    .await?;
    if entries.is_empty() {
        return empty_page_turns(conn, thread_id, cursor, max_entry_seq).await;
    }
    let (lo, hi) = (
        entries.first().map_or(0, |entry| entry.seq),
        entries.last().map_or(0, |entry| entry.seq),
    );
    let mut rows = sqlx::query_as!(
        TurnRow,
        "SELECT * FROM turns
         WHERE thread_id = ?
           AND id IN (
             SELECT turn_id FROM entries
             WHERE thread_id = ? AND seq BETWEEN ? AND ? AND turn_id IS NOT NULL
           )
         ORDER BY seq ASC",
        thread_id.as_str(),
        thread_id.as_str(),
        lo,
        hi
    )
    .fetch_all(&mut *conn)
    .await?;
    let starters = sqlx::query!(
        "SELECT MIN(t.seq) AS \"min_seq?: i64\", MAX(t.seq) AS \"max_seq?: i64\"
         FROM turns t
         WHERE t.thread_id = ?
           AND EXISTS (
             SELECT 1 FROM entries e
             WHERE e.thread_id = t.thread_id AND e.turn_id = t.id
               AND e.seq BETWEEN ? AND ?
           )
           AND NOT EXISTS (
             SELECT 1 FROM entries earlier
             WHERE earlier.thread_id = t.thread_id
               AND earlier.turn_id = t.id AND earlier.seq < ?
           )",
        thread_id.as_str(),
        lo,
        hi,
        lo
    )
    .fetch_one(&mut *conn)
    .await?;
    if let (Some(min_start), Some(max_start)) = (starters.min_seq, starters.max_seq) {
        let prev_bearing: Option<i64> = sqlx::query_scalar!(
            "SELECT MAX(t.seq) AS \"seq?: i64\" FROM turns t
             WHERE t.thread_id = ? AND t.seq < ?
               AND EXISTS (
                 SELECT 1 FROM entries e
                 WHERE e.thread_id = t.thread_id AND e.turn_id = t.id
               )",
            thread_id.as_str(),
            min_start
        )
        .fetch_one(&mut *conn)
        .await?;
        let owned = sqlx::query_as!(
            TurnRow,
            "SELECT * FROM turns t
             WHERE t.thread_id = ? AND t.seq > ? AND t.seq <= ?
               AND NOT EXISTS (
                 SELECT 1 FROM entries e
                 WHERE e.thread_id = t.thread_id AND e.turn_id = t.id
               )
             ORDER BY t.seq ASC",
            thread_id.as_str(),
            prev_bearing.unwrap_or(0),
            max_start
        )
        .fetch_all(&mut *conn)
        .await?;
        rows.extend(owned);
    }
    let include_trailing = match cursor {
        EntryCursor::Latest => true,
        EntryCursor::Before { .. } => false,
        EntryCursor::After { seq } => !has_more || max_entry_seq.is_some_and(|max| seq >= max),
    };
    if include_trailing {
        rows.extend(trailing_turns(conn, thread_id).await?);
    }
    summarize_turns(rows)
}

async fn empty_page_turns(
    conn: &mut SqliteConnection,
    thread_id: &ThreadId,
    cursor: EntryCursor,
    max_entry_seq: Option<i64>,
) -> Result<Vec<viz_protocol::TurnSummary>, StoreError> {
    match cursor {
        EntryCursor::Latest => {
            if max_entry_seq.is_some() {
                return Ok(Vec::new());
            }
            let rows = sqlx::query_as!(
                TurnRow,
                "SELECT * FROM turns WHERE thread_id = ? ORDER BY seq ASC",
                thread_id.as_str()
            )
            .fetch_all(&mut *conn)
            .await?;
            summarize_turns(rows)
        }
        EntryCursor::Before { .. } => Ok(Vec::new()),
        EntryCursor::After { seq } => {
            if max_entry_seq.is_none_or(|max| seq >= max) {
                let rows = trailing_turns(conn, thread_id).await?;
                summarize_turns(rows)
            } else {
                Ok(Vec::new())
            }
        }
    }
}

async fn trailing_turns(
    conn: &mut SqliteConnection,
    thread_id: &ThreadId,
) -> Result<Vec<TurnRow>, StoreError> {
    let last_bearing: Option<i64> = sqlx::query_scalar!(
        "SELECT MAX(t.seq) AS \"seq?: i64\" FROM turns t
         WHERE t.thread_id = ?
           AND EXISTS (
             SELECT 1 FROM entries e
             WHERE e.thread_id = t.thread_id AND e.turn_id = t.id
           )",
        thread_id.as_str()
    )
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query_as!(
        TurnRow,
        "SELECT * FROM turns t
         WHERE t.thread_id = ? AND t.seq > ?
           AND NOT EXISTS (
             SELECT 1 FROM entries e
             WHERE e.thread_id = t.thread_id AND e.turn_id = t.id
           )
         ORDER BY t.seq ASC",
        thread_id.as_str(),
        last_bearing.unwrap_or(0)
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(StoreError::from)
}

fn summarize_turns(rows: Vec<TurnRow>) -> Result<Vec<viz_protocol::TurnSummary>, StoreError> {
    let mut turns = rows
        .into_iter()
        .map(TurnRow::into_summary)
        .collect::<Result<Vec<_>, _>>()?;
    turns.sort_by_key(|turn| turn.seq);
    turns.dedup_by(|left, right| left.id == right.id);
    Ok(turns)
}

#[derive(Debug)]
struct EntryRow {
    seq: i64,
    id: String,
    thread_id: String,
    turn_id: Option<String>,
    data_json: String,
    created_at: i64,
}

impl EntryRow {
    fn into_entry(self) -> Result<Entry, StoreError> {
        let id: EntryId = super::parse_id(&self.id, "entry")?;
        let thread_id = parse_thread_id(&self.thread_id)?;
        let turn_id = self.turn_id.as_deref().map(parse_turn_id).transpose()?;
        let data: EntryData = serde_json::from_str(&self.data_json)?;
        Ok(Entry {
            seq: self.seq,
            id,
            thread_id,
            turn_id,
            data,
            created_at: self.created_at,
        })
    }
}

#[derive(Debug)]
struct EntryStamp {
    seq: i64,
    created_at: i64,
}
