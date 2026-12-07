//! Persisted harness question requests.

use sqlx::SqliteConnection;
use viz_protocol::{
    HarnessRequestId, RequestBody, RequestBodyView, RequestState, RunId, RunRequest, ThreadId,
    Withdrawal,
};

use super::{from_json, json, now};
use crate::{
    error::Error,
    workspace::{
        StoredId,
        decisions::requests::{self, Command},
    },
};

/// The raw row shape before ids and JSON are decoded.
#[derive(Debug, sqlx::FromRow)]
struct RequestRow {
    id: Vec<u8>,
    thread: Vec<u8>,
    run: Vec<u8>,
    created_at: i64,
    body: String,
    state: String,
}

fn decode(row: RequestRow) -> Result<RunRequest, Error> {
    Ok(RunRequest {
        id: HarnessRequestId::from_stored(&row.id)?,
        thread: ThreadId::from_stored(&row.thread)?,
        run: RunId::from_stored(&row.run)?,
        created_at: row.created_at,
        body: RequestBodyView::Inline(from_json(&row.body)?),
        state: from_json(&row.state)?,
    })
}

fn inline_body(request: &RunRequest) -> Result<&RequestBody, Error> {
    request
        .body
        .inline()
        .ok_or_else(|| Error::corrupt("a request read from storage is inline"))
}

pub(in crate::workspace) async fn read_request(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<RunRequest>, Error> {
    let __sqlx_arg103_0 = id.stored();
    let __sqlx_arg103_1 = thread.stored();
    let row = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE id = ?1 AND thread = ?2",
        __sqlx_arg103_0,
        __sqlx_arg103_1,
    )
    .fetch_optional(db)
    .await?;
    row.map(decode).transpose()
}

pub(in crate::workspace) async fn request_state(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<RequestState>, Error> {
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM run_requests WHERE id = ?1 AND thread = ?2")
            .bind(id.stored())
            .bind(thread.stored())
            .fetch_optional(db)
            .await?;
    state.as_deref().map(from_json).transpose()
}

/// Records a reply channel that closed. At settlement, pending questions
/// instead take the run's withdrawal reason.
pub(in crate::workspace) async fn withdraw_gone(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
    include_pending: bool,
) -> Result<(), Error> {
    let gone = RequestState::Withdrawn {
        at: now(),
        reason: Withdrawal::Harness,
    };
    let __sqlx_arg104_0 = id.stored();
    let __sqlx_arg104_1 = thread.stored();
    let __sqlx_arg104_2 = json(&gone)?;
    let __sqlx_arg104_3 = include_pending;
    sqlx::query!(
        "UPDATE run_requests SET state = ?3, pending = 0
         WHERE id = ?1 AND thread = ?2
           AND (json_extract(state, '$.type') = 'answered' OR (?4 AND pending = 1))",
        __sqlx_arg104_0,
        __sqlx_arg104_1,
        __sqlx_arg104_2,
        __sqlx_arg104_3,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::workspace) async fn pending_requests(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<RunRequest>, Error> {
    let __sqlx_arg105_0 = thread.stored();
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE thread = ?1 AND pending = 1 ORDER BY id",
        __sqlx_arg105_0,
    )
    .fetch_all(db)
    .await?;
    rows.into_iter().map(decode).collect()
}

/// Reads at most `limit` pending requests after `after`, plus one lookahead
/// row. The caller stops at its byte budget and keeps the lookahead as the
/// continuation signal.
pub(in crate::workspace) async fn pending_requests_after(
    db: &mut SqliteConnection,
    thread: ThreadId,
    after: Option<HarnessRequestId>,
    limit: usize,
) -> Result<Vec<RunRequest>, Error> {
    super::require_thread(db, thread).await?;
    let limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let __sqlx_arg106_0 = thread.stored();
    let __sqlx_arg106_1 = after.map(StoredId::stored);
    let __sqlx_arg106_2 = limit;
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE thread = ?1 AND pending = 1 AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3",
        __sqlx_arg106_0,
        __sqlx_arg106_1,
        __sqlx_arg106_2,
    )
    .fetch_all(db)
    .await?;
    rows.into_iter().map(decode).collect()
}

pub(in crate::workspace) async fn save_request_state(
    db: &mut SqliteConnection,
    request: &RunRequest,
) -> Result<(), Error> {
    let __sqlx_arg107_0 = request.id.stored();
    let __sqlx_arg107_1 = json(&request.state)?;
    let __sqlx_arg107_2 = matches!(request.state, RequestState::Pending);
    sqlx::query!(
        "UPDATE run_requests SET state = ?2, pending = ?3 WHERE id = ?1",
        __sqlx_arg107_0,
        __sqlx_arg107_1,
        __sqlx_arg107_2,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::workspace) async fn insert_request(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
    body: RequestBody,
) -> Result<RunRequest, Error> {
    let request = RunRequest {
        id: HarnessRequestId::new(),
        thread,
        run,
        created_at: now(),
        body: RequestBodyView::Inline(body),
        state: RequestState::Pending,
    };
    let body = inline_body(&request)?;
    let __sqlx_arg108_0 = request.id.stored();
    let __sqlx_arg108_1 = thread.stored();
    let __sqlx_arg108_2 = run.stored();
    let __sqlx_arg108_3 = request.created_at;
    let __sqlx_arg108_4 = json(body)?;
    let __sqlx_arg108_5 = json(&request.state)?;
    sqlx::query!(
        "INSERT INTO run_requests (id, thread, run, created_at, body, state, pending)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
        __sqlx_arg108_0,
        __sqlx_arg108_1,
        __sqlx_arg108_2,
        __sqlx_arg108_3,
        __sqlx_arg108_4,
        __sqlx_arg108_5,
    )
    .execute(db)
    .await?;
    Ok(request)
}

/// Withdraws the pending requests of `run`, or of every run, and returns the
/// threads that had one.
pub(in crate::workspace) async fn withdraw_pending(
    db: &mut SqliteConnection,
    run: Option<RunId>,
    reason: Withdrawal,
) -> Result<Vec<ThreadId>, Error> {
    let __sqlx_arg109_0 = run.map(StoredId::stored);
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE pending = 1 AND (?1 IS NULL OR run = ?1)",
        __sqlx_arg109_0,
    )
    .fetch_all(&mut *db)
    .await?;
    let pending = rows
        .into_iter()
        .map(decode)
        .collect::<Result<Vec<_>, Error>>()?;
    let at = now();
    let mut threads = Vec::new();
    for mut request in pending {
        let body = inline_body(&request)?;
        if let Ok(state) = requests::decide(
            &request.state,
            body,
            requests::Asker { parent: None },
            Command::Withdraw(reason),
            at,
        ) {
            request.state = state;
            save_request_state(db, &request).await?;
            if !threads.contains(&request.thread) {
                threads.push(request.thread);
            }
        }
    }
    Ok(threads)
}

/// Reads a request body bounded to `limit` bytes. `None` means the row does
/// not exist in `thread`.
pub(in crate::workspace) async fn read_request_body(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
    limit: usize,
) -> Result<Option<(Vec<u8>, u64)>, Error> {
    let limit = i64::try_from(limit).map_err(Error::corrupt)?;
    let __sqlx_arg110_0 = id.stored();
    let __sqlx_arg110_1 = thread.stored();
    let __sqlx_arg110_2 = limit;
    let row = sqlx::query!(
        "SELECT COALESCE(length(CAST(body AS BLOB)), 0) AS \"total!: i64\",
                COALESCE(substr(CAST(body AS BLOB), 1, ?3), X'') AS \"bytes!: Vec<u8>\"
         FROM run_requests WHERE id = ?1 AND thread = ?2",
        __sqlx_arg110_0,
        __sqlx_arg110_1,
        __sqlx_arg110_2,
    )
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let total = row.total;
    Ok(Some((row.bytes, total.cast_unsigned())))
}
