//! Persisted harness question requests.

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use viz_protocol::{
    HarnessRequestId, RequestBody, RequestBodyView, RequestState, RunId, RunRequest, ThreadId,
    Withdrawal,
};

use super::{from_json, json, now};
use crate::{
    error::Error,
    workspace::decisions::requests::{self, Command},
};

const COLUMNS: &str = "id, thread, run, created_at, body, state";

type Raw = (HarnessRequestId, ThreadId, RunId, i64, String, String);

fn request(row: &Row<'_>) -> rusqlite::Result<Raw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn decode((id, thread, run, created_at, body, state): Raw) -> Result<RunRequest, Error> {
    Ok(RunRequest {
        id,
        thread,
        run,
        created_at,
        body: RequestBodyView::Inline(from_json(&body)?),
        state: from_json(&state)?,
    })
}

pub(in crate::workspace) fn read_request(
    db: &Connection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<RunRequest>, Error> {
    db.query_row(
        &format!("SELECT {COLUMNS} FROM run_requests WHERE id = ?1 AND thread = ?2"),
        params![id, thread],
        request,
    )
    .optional()?
    .map(decode)
    .transpose()
}

pub(in crate::workspace) fn request_state(
    db: &Connection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<RequestState>, Error> {
    db.prepare_cached("SELECT state FROM run_requests WHERE id = ?1 AND thread = ?2")?
        .query_row(params![id, thread], |row| row.get::<_, String>(0))
        .optional()?
        .as_deref()
        .map(from_json)
        .transpose()
}

/// Records a reply channel that closed. At settlement, pending questions
/// instead take the run's withdrawal reason.
pub(in crate::workspace) fn withdraw_gone(
    db: &Connection,
    thread: ThreadId,
    id: HarnessRequestId,
    include_pending: bool,
) -> Result<(), Error> {
    let gone = RequestState::Withdrawn {
        at: now(),
        reason: Withdrawal::Harness,
    };
    db.execute(
        "UPDATE run_requests SET state = ?3, pending = 0
         WHERE id = ?1 AND thread = ?2
           AND (json_extract(state, '$.type') = 'answered' OR (?4 AND pending = 1))",
        params![id, thread, json(&gone)?, include_pending],
    )?;
    Ok(())
}

pub(in crate::workspace) fn pending_requests(
    db: &Connection,
    thread: ThreadId,
) -> Result<Vec<RunRequest>, Error> {
    db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM run_requests WHERE thread = ?1 AND pending = 1 ORDER BY id"
    ))?
    .query_map([thread], request)?
    .map(|row| decode(row?))
    .collect()
}

/// Reads at most `limit` pending requests after `after`, plus one lookahead
/// row. The caller stops at its byte budget and keeps the lookahead as the
/// continuation signal.
pub(in crate::workspace) fn pending_requests_after(
    db: &Connection,
    thread: ThreadId,
    after: Option<HarnessRequestId>,
    limit: usize,
) -> Result<Vec<RunRequest>, Error> {
    super::require_thread(db, thread)?;
    let limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    db.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM run_requests
         WHERE thread = ?1 AND pending = 1 AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3"
    ))?
    .query_map(params![thread, after, limit], request)?
    .map(|row| decode(row?))
    .collect()
}

pub(in crate::workspace) fn save_request_state(
    db: &Connection,
    request: &RunRequest,
) -> Result<(), Error> {
    db.execute(
        "UPDATE run_requests SET state = ?2, pending = ?3 WHERE id = ?1",
        params![
            request.id,
            json(&request.state)?,
            matches!(request.state, RequestState::Pending)
        ],
    )?;
    Ok(())
}

pub(in crate::workspace) fn insert_request(
    db: &Connection,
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
    db.execute(
        "INSERT INTO run_requests (id, thread, run, created_at, body, state, pending)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
        params![
            request.id,
            thread,
            run,
            request.created_at,
            json(
                request
                    .body
                    .inline()
                    .expect("a newly stored request is inline")
            )?,
            json(&request.state)?
        ],
    )?;
    Ok(request)
}

/// Withdraws the pending requests of `run`, or of every run, and returns the
/// threads that had one.
pub(in crate::workspace) fn withdraw_pending(
    db: &Connection,
    run: Option<RunId>,
    reason: Withdrawal,
) -> Result<Vec<ThreadId>, Error> {
    let pending = db
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM run_requests WHERE pending = 1 AND (?1 IS NULL OR run = ?1)"
        ))?
        .query_map([run], request)?
        .map(|row| decode(row?))
        .collect::<Result<Vec<_>, Error>>()?;
    let at = now();
    let mut threads = Vec::new();
    for mut request in pending {
        if let Ok(state) = requests::decide(
            &request.state,
            request
                .body
                .inline()
                .expect("a request read from storage is inline"),
            requests::Asker { parent: None },
            Command::Withdraw(reason),
            at,
        ) {
            request.state = state;
            save_request_state(db, &request)?;
            if !threads.contains(&request.thread) {
                threads.push(request.thread);
            }
        }
    }
    Ok(threads)
}

/// Reads one byte range of a request body. `None` means the row does not
/// exist in `thread`.
pub(in crate::workspace) fn read_request_body(
    db: &Connection,
    thread: ThreadId,
    id: HarnessRequestId,
    offset: u64,
    len: usize,
) -> Result<Option<(Vec<u8>, u64)>, Error> {
    let start = offset
        .checked_add(1)
        .and_then(|start| i64::try_from(start).ok())
        .ok_or_else(|| Error::invalid("request body offset is past end of row"))?;
    let len = i64::try_from(len).map_err(Error::corrupt)?;
    let row = db
        .query_row(
            "SELECT length(CAST(body AS BLOB)),
                    substr(CAST(body AS BLOB), ?3, ?4)
             FROM run_requests WHERE id = ?1 AND thread = ?2",
            params![id, thread, start, len],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?;
    let Some((total, bytes)) = row else {
        return Ok(None);
    };
    let total = total.cast_unsigned();
    if offset > total {
        return Err(Error::invalid("request body offset is past end of row"));
    }
    Ok(Some((bytes, total)))
}
