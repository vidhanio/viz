//! Questions: the durable request rows, answer rules, and the turn-owned
//! reply channels that deliver committed answers.

use std::{collections::HashMap, future::poll_fn, sync::Arc, task::Poll, time::Duration};

use sqlx::SqliteConnection;
use tokio::{sync::oneshot, time::Instant};
use viz_protocol::{
    AnswerRequest, AnsweredBy, AnsweredRequest, HarnessRequestId, RequestAnswer, RequestBody,
    RequestBodyView, RequestPage, RequestState, RunId, RunRequest, RunStatus, ThreadId, Withdrawal,
    limits, question_fields,
};

use super::{
    Workspace, from_json, json, now, runs,
    threads::{self, StoredThread},
};
use crate::{error::Error, workspace::StoredId};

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

fn decode(row: &RequestRow) -> Result<RunRequest, Error> {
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
    let id_key = id.stored();
    let thread_key = thread.stored();
    let row = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE id = ?1 AND thread = ?2",
        id_key,
        thread_key,
    )
    .fetch_optional(db)
    .await?;
    row.as_ref().map(decode).transpose()
}

pub(in crate::workspace) async fn request_state(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<RequestState>, Error> {
    let id_key = id.stored();
    let thread_key = thread.stored();
    let state: Option<String> = sqlx::query_scalar!(
        "SELECT state FROM run_requests WHERE id = ?1 AND thread = ?2",
        id_key,
        thread_key,
    )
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
    let id_key_2 = id.stored();
    let thread_key_2 = thread.stored();
    let gone_json = json(&gone)?;
    let include_pending_value = include_pending;
    sqlx::query!(
        "UPDATE run_requests SET state = ?3, pending = 0
         WHERE id = ?1 AND thread = ?2
           AND (json_extract(state, '$.type') = 'answered' OR (?4 AND pending = 1))",
        id_key_2,
        thread_key_2,
        gone_json,
        include_pending_value,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::workspace) async fn pending_requests(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<RunRequest>, Error> {
    let thread_key_3 = thread.stored();
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE thread = ?1 AND pending = 1 ORDER BY id",
        thread_key_3,
    )
    .fetch_all(db)
    .await?;
    rows.iter().map(decode).collect()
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
    threads::require_thread(db, thread).await?;
    let limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let thread_key_4 = thread.stored();
    let after_key = after.map(StoredId::stored);
    let limit_value = limit;
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE thread = ?1 AND pending = 1 AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3",
        thread_key_4,
        after_key,
        limit_value,
    )
    .fetch_all(db)
    .await?;
    rows.iter().map(decode).collect()
}

pub(in crate::workspace) async fn save_request_state(
    db: &mut SqliteConnection,
    request: &RunRequest,
) -> Result<(), Error> {
    let request_key = request.id.stored();
    let state_json = json(&request.state)?;
    let is_pending = matches!(request.state, RequestState::Pending);
    sqlx::query!(
        "UPDATE run_requests SET state = ?2, pending = ?3 WHERE id = ?1",
        request_key,
        state_json,
        is_pending,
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
    let request_key_2 = request.id.stored();
    let thread_key_5 = thread.stored();
    let run_key = run.stored();
    let request_created_at = request.created_at;
    let body_json = json(body)?;
    let state_json_2 = json(&request.state)?;
    sqlx::query!(
        "INSERT INTO run_requests (id, thread, run, created_at, body, state, pending)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
        request_key_2,
        thread_key_5,
        run_key,
        request_created_at,
        body_json,
        state_json_2,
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
    let run_key_2 = run.map(StoredId::stored);
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body, state FROM run_requests
         WHERE pending = 1 AND (?1 IS NULL OR run = ?1)",
        run_key_2,
    )
    .fetch_all(&mut *db)
    .await?;
    let pending = rows.iter().map(decode).collect::<Result<Vec<_>, Error>>()?;
    let at = now();
    let mut threads = Vec::new();
    for mut request in pending {
        let body = inline_body(&request)?;
        if let Ok(state) = decide(
            &request.state,
            body,
            Asker { parent: None },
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
    let id_key_3 = id.stored();
    let thread_key_6 = thread.stored();
    let limit_value_2 = limit;
    let row = sqlx::query!(
        "SELECT COALESCE(length(CAST(body AS BLOB)), 0) AS \"total!: i64\",
                COALESCE(substr(CAST(body AS BLOB), 1, ?3), X'') AS \"bytes!: Vec<u8>\"
         FROM run_requests WHERE id = ?1 AND thread = ?2",
        id_key_3,
        thread_key_6,
        limit_value_2,
    )
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let total = row.total;
    Ok(Some((row.bytes, total.cast_unsigned())))
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Rejection {
    #[error("the request was already answered or withdrawn")]
    Settled,
    #[error("the answer does not fit the request: {0}")]
    InvalidAnswer(&'static str),
    #[error("only the user or the delegating thread's agent may answer")]
    NotAllowed,
}

/// How a pending request stops waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    Answer {
        by: AnsweredBy,
        answer: RequestAnswer,
    },
    Withdraw(Withdrawal),
}

/// Who asked: the request's thread and the thread that delegated it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Asker {
    pub(crate) parent: Option<ThreadId>,
}

/// The request's next state.
///
/// # Errors
/// When the request no longer waits, the answerer may not answer it, or the
/// answer does not fit the request.
pub(crate) fn decide(
    state: &RequestState,
    body: &RequestBody,
    asker: Asker,
    command: Command,
    now: i64,
) -> Result<RequestState, Rejection> {
    if *state != RequestState::Pending {
        return Err(Rejection::Settled);
    }
    let (by, answer) = match command {
        Command::Withdraw(reason) => return Ok(RequestState::Withdrawn { at: now, reason }),
        Command::Answer { by, answer } => (by, answer),
    };
    if let AnsweredBy::Agent(thread) = by
        && asker.parent != Some(thread)
    {
        return Err(Rejection::NotAllowed);
    }
    match (body, &answer) {
        (RequestBody::Question { .. }, RequestAnswer::Decline) => {}
        (RequestBody::Question { schema, .. }, RequestAnswer::Accept { fields }) => {
            let form = question_fields(schema);
            for (name, value) in fields {
                let field = form
                    .iter()
                    .find(|field| field.name == name)
                    .ok_or(Rejection::InvalidAnswer("a field is not in the form"))?;
                if !field.accepts(value) {
                    return Err(Rejection::InvalidAnswer(
                        "a field contains an invalid value",
                    ));
                }
            }
            if form
                .iter()
                .any(|field| field.required && !fields.contains_key(field.name))
            {
                return Err(Rejection::InvalidAnswer("a required field is missing"));
            }
        }
    }
    Ok(RequestState::Answered {
        at: now,
        by,
        answer,
    })
}

/// Why a run's remaining requests stop waiting when it settles. A run is
/// interrupted only when the server stops.
#[must_use]
pub(crate) const fn on_settle(status: RunStatus) -> Withdrawal {
    match status {
        RunStatus::Cancelled => Withdrawal::Cancelled,
        RunStatus::Interrupted => Withdrawal::Restarted,
        RunStatus::Queued | RunStatus::Running | RunStatus::Completed | RunStatus::Failed => {
            Withdrawal::TurnEnded
        }
    }
}

/// How long a failed withdrawal waits before its first retry, and at most.
const WITHDRAW_RETRY_MIN: Duration = Duration::from_millis(250);
const WITHDRAW_RETRY_MAX: Duration = Duration::from_secs(30);

/// The harness questions of one attempt, owned by the task driving it.
#[derive(Default)]
pub(super) struct Replies {
    /// Questions the harness waits on, by the channel its answer goes back
    /// on.
    waiting: HashMap<HarnessRequestId, oneshot::Sender<RequestAnswer>>,
    /// Questions the harness gave up on whose withdrawal has not committed,
    /// kept until it does so the row never stays answerable with no one to
    /// answer.
    withdrawing: HashMap<HarnessRequestId, Retry>,
}

/// When a failed withdrawal is tried again.
#[derive(Debug, Clone, Copy)]
struct Retry {
    at: Instant,
    delay: Duration,
}

impl Replies {
    pub(super) fn insert(&mut self, id: HarnessRequestId, reply: oneshot::Sender<RequestAnswer>) {
        self.waiting.insert(id, reply);
    }

    /// A question whose harness stopped waiting for the answer.
    pub(super) async fn closed(&mut self) -> HarnessRequestId {
        poll_fn(|cx| {
            for (&id, reply) in &mut self.waiting {
                if reply.poll_closed(cx).is_ready() {
                    return Poll::Ready(id);
                }
            }
            Poll::Pending
        })
        .await
    }

    /// The failed withdrawal to try next, and when.
    pub(super) fn next_retry(&self) -> Option<(HarnessRequestId, Instant)> {
        self.withdrawing
            .iter()
            .min_by_key(|(_, retry)| retry.at)
            .map(|(&id, retry)| (id, retry.at))
    }

    /// Records that the harness no longer waits on `id`. A failed write keeps
    /// the id and schedules a retry with backoff ([`Replies::next_retry`]).
    pub(super) async fn withdraw(
        &mut self,
        ws: &Workspace,
        thread: ThreadId,
        id: HarnessRequestId,
    ) {
        self.waiting.remove(&id);
        let written = ws
            .db
            .write(async move |tx| withdraw_gone(tx, thread, id, true).await)
            .await;
        match written {
            Ok(()) => {
                self.withdrawing.remove(&id);
            }
            Err(error) => {
                tracing::warn!(%thread, error = %viz_rpc::Report(&error), "withdrawing a harness request; retrying");
                let delay = self
                    .withdrawing
                    .get(&id)
                    .map_or(WITHDRAW_RETRY_MIN, |retry| {
                        (retry.delay * 2).min(WITHDRAW_RETRY_MAX)
                    });
                self.withdrawing.insert(
                    id,
                    Retry {
                        at: Instant::now() + delay,
                        delay,
                    },
                );
            }
        }
    }

    pub(super) async fn deliver(&mut self, ws: &Workspace, thread: ThreadId) -> Result<(), Error> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        let ids = self.waiting.keys().copied().collect::<Vec<_>>();
        let states = ws
            .db
            .read(async move |db| {
                let mut states = Vec::with_capacity(ids.len());
                for id in ids {
                    states.push((id, request_state(db, thread, id).await?));
                }
                Ok(states)
            })
            .await?;
        for (id, state) in states {
            match state {
                Some(RequestState::Pending) => {}
                Some(RequestState::Answered { answer, .. }) => {
                    let Some(reply) = self.waiting.remove(&id) else {
                        continue;
                    };
                    if reply.send(answer).is_err() {
                        self.withdraw(ws, thread, id).await;
                    }
                }
                Some(RequestState::Withdrawn { .. }) | None => {
                    self.waiting.remove(&id);
                }
            }
        }
        Ok(())
    }

    /// Every question still open here, waited on or being withdrawn, for
    /// the attempt's settlement to withdraw.
    pub(super) fn into_ids(self) -> Vec<HarnessRequestId> {
        self.waiting
            .into_keys()
            .chain(self.withdrawing.into_keys())
            .collect()
    }
}

impl Workspace {
    /// A question belongs to the active attempt only while it can still take
    /// input. The writer orders admission against stop, steer, and deletion.
    pub(super) async fn admit_request(
        &self,
        thread: ThreadId,
        run: RunId,
        body: RequestBody,
    ) -> Result<Option<HarnessRequestId>, Error> {
        self.db
            .write(async move |tx| {
                if runs::status(tx, thread, run).await? != Some(RunStatus::Running)
                    || runs::stop_requested(tx, run).await?
                    || runs::steer_requested(tx, run).await?
                {
                    return Ok(None);
                }
                let watched = tx.is_watched(thread);
                let request = insert_request(tx, thread, run, body).await?;
                threads::touch(tx, thread, |current| threads::on_request(current, watched)).await?;
                Ok(Some(request.id))
            })
            .await
    }

    /// One page of pending requests, oldest first, bounded by the response
    /// frame. `next` is the cursor for the following page.
    pub(crate) async fn requests(
        &self,
        thread: ThreadId,
        after: Option<HarnessRequestId>,
        limit: usize,
    ) -> Result<RequestPage, Error> {
        let requests = self
            .db
            .read(async move |db| pending_requests_after(db, thread, after, limit).await)
            .await?;
        let (requests, next) = threads::request_page(requests, limit, limits::PAGE_WIRE_BYTES);
        Ok(RequestPage { requests, next })
    }

    /// Reads the complete question on its owning environment within the
    /// caller's limit.
    pub(crate) async fn request_body(
        &self,
        input: viz_protocol::ReadRequestBody,
    ) -> Result<RequestBody, Error> {
        let limit = crate::rpc::bounded(limits::REQUEST_BODY_BYTES, input.max_bytes);
        let (bytes, total) = self
            .db
            .read(async move |db| {
                read_request_body(db, input.thread, input.request, limit)
                    .await?
                    .ok_or_else(|| {
                        Error::not_found(format!(
                            "no request {} in thread {}",
                            input.request, input.thread
                        ))
                    })
            })
            .await?;
        crate::rpc::whole("request body", total, limit)?;
        serde_json::from_slice(&bytes).map_err(Error::corrupt)
    }

    /// Resolves a pending request even if the RPC caller disconnects while
    /// the decision is being saved.
    ///
    /// `from` is the environment the answer comes from, `None` for this one. An
    /// agent may answer only for a thread it delegated, from the environment
    /// it delegated from.
    pub(crate) async fn answer(
        self: &Arc<Self>,
        input: AnswerRequest,
        by: AnsweredBy,
        from: Option<String>,
    ) -> Result<AnsweredRequest, Error> {
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move { workspace.apply_answer(input, by, from).await })
            .await
            .map_err(Error::worker("answer"))?
    }

    async fn apply_answer(
        self: &Arc<Self>,
        input: AnswerRequest,
        by: AnsweredBy,
        from: Option<String>,
    ) -> Result<AnsweredRequest, Error> {
        let AnswerRequest {
            thread,
            request: id,
            answer,
            ..
        } = input;
        let ws = Arc::clone(self);
        let request = self
            .db
            .write(async move |tx| {
                let mut request = read_request(tx, thread, id).await?.ok_or_else(|| {
                    Error::not_found(format!("no request {id} in thread {thread}"))
                })?;
                let binding = StoredThread::require(tx, thread).await?.into_binding();
                let asker = Asker {
                    parent: binding
                        .parent
                        .filter(|_| binding.parent_environment == from),
                };
                let body = inline_body(&request)?;
                request.state = decide(
                    &request.state,
                    body,
                    asker,
                    Command::Answer { by, answer },
                    now(),
                )?;
                save_request_state(tx, &request).await?;
                tx.after(move || ws.wake(thread));
                Ok(request)
            })
            .await?;
        Ok(AnsweredRequest {
            thread,
            request: request.id,
            run: request.run,
            state: request.state,
        })
    }
}
