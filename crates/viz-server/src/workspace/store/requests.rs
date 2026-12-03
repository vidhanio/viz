//! Persisted harness question requests.

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use viz_protocol::{
    HarnessRequestId, RequestBody, RequestState, RunId, RunRequest, ThreadId, Withdrawal,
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
        body: from_json(&body)?,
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
        body,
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
            json(&request.body)?,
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
            &request.body,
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
