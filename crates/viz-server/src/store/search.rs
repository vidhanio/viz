//! Full-text transcript search over FTS5.

use viz_protocol::{EntryData, EntryId, SearchHit, ThreadId};

use super::{Store, StoreError, parse_id, parse_thread_id, text, validated_limit};

impl Store {
    /// Searches indexed transcript entries with FTS5.
    /// Query words are matched as quoted FTS terms; punctuation separates
    /// terms rather than becoming FTS syntax.
    /// # Errors
    /// Returns [`StoreError::Invalid`] when `limit` is zero or exceeds
    /// [`super::MAX_PAGE_SIZE`], or another [`StoreError`] on database or
    /// decoding failure.
    pub async fn search(
        &self,
        query: &str,
        thread_id: Option<ThreadId>,
        limit: u32,
    ) -> Result<Vec<SearchHit>, StoreError> {
        let limit = validated_limit(limit)?;
        let terms = text::search_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let match_query = terms
            .iter()
            .enumerate()
            .map(|(index, term)| {
                if index + 1 == terms.len() {
                    format!("\"{term}\"*")
                } else {
                    format!("\"{term}\"")
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let thread_key = thread_id.as_ref().map(ThreadId::as_str);
        let rows = sqlx::query_as!(
            SearchRow,
            "SELECT entries.id, entries.seq, entries.thread_id, threads.title AS thread_title,
                    entries.created_at, entries.data_json
             FROM entries_fts
             JOIN entries ON entries.seq = entries_fts.rowid
             JOIN threads ON threads.id = entries.thread_id
             WHERE entries_fts MATCH ? AND (? IS NULL OR entries.thread_id = ?)
             ORDER BY bm25(entries_fts), entries.seq DESC
             LIMIT ?",
            &match_query,
            thread_key,
            thread_key,
            i64::from(limit)
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(|row| row.into_hit(&terms)).collect()
    }
}

#[derive(Debug)]
struct SearchRow {
    id: String,
    seq: i64,
    thread_id: String,
    thread_title: String,
    created_at: i64,
    data_json: String,
}

impl SearchRow {
    fn into_hit(self, terms: &[String]) -> Result<SearchHit, StoreError> {
        let thread_id = parse_thread_id(&self.thread_id)?;
        let entry_id: EntryId = parse_id(&self.id, "entry")?;
        let data: EntryData = serde_json::from_str(&self.data_json)?;
        let snippet = text::excerpt(&text::searchable_text(&data), terms);
        Ok(SearchHit {
            thread_id,
            entry_id,
            entry_seq: self.seq,
            thread_title: self.thread_title,
            snippet,
            created_at: self.created_at,
        })
    }
}
