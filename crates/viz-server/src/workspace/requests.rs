//! Questions: the durable request rows, answer rules, and the turn-owned
//! reply channels that deliver committed answers.

use std::{collections::HashMap, future::poll_fn, sync::Arc, task::Poll, time::Duration};

use sqlx::SqliteConnection;
use tokio::{sync::oneshot, time::Instant};
use viz_protocol::{
    AnswerRequest, AnsweredBy, AnsweredRequest, HarnessRequestId, RequestAnswer, RequestBody,
    RequestPage, RequestState, RunId, RunRequest, RunStatus, ThreadId, Withdrawal, limits,
};

use super::{
    Workspace,
    db::Tx,
    now, runs,
    threads::{self, StoredThread},
    transcript::serialized_len,
};
use crate::{error::Error, workspace::StoredId};

/// A stored request always carries the complete body.
pub(super) type StoredRequest = RunRequest<RequestBody>;

/// The flat columns of a `run_requests` row.
#[derive(Debug, sqlx::FromRow)]
struct RequestRow {
    id: Vec<u8>,
    thread: Vec<u8>,
    run: Vec<u8>,
    created_at: i64,
    body_json: String,
    state_kind: String,
    settled_at: Option<i64>,
    outcome_json: Option<String>,
}

impl RequestRow {
    fn decode_all(rows: Vec<Self>) -> Result<Vec<StoredRequest>, Error> {
        rows.into_iter().map(Self::decode).collect()
    }

    fn decode(self) -> Result<StoredRequest, Error> {
        let id = HarnessRequestId::from_stored(&self.id)?;
        let thread = ThreadId::from_stored(&self.thread)?;
        let run = RunId::from_stored(&self.run)?;
        let body: RequestBody = serde_json::from_str(&self.body_json).map_err(|error| {
            Error::corrupt(format_args!("a stored request body is malformed: {error}"))
        })?;
        let state = StoredState {
            kind: self.state_kind,
            settled_at: self.settled_at,
            outcome_json: self.outcome_json,
        }
        .decode()?;
        Ok(RunRequest {
            id,
            thread,
            run,
            created_at: self.created_at,
            body,
            state,
        })
    }
}

/// The state columns of a request row.
#[derive(Debug, sqlx::FromRow)]
struct StoredState {
    kind: String,
    settled_at: Option<i64>,
    outcome_json: Option<String>,
}

impl StoredState {
    fn decode(self) -> Result<RequestState, Error> {
        let malformed = || Error::corrupt("a stored request state is malformed");
        match self.kind.as_str() {
            "pending" => Ok(RequestState::Pending),
            kind => {
                let at = self.settled_at.ok_or_else(malformed)?;
                let outcome_json = self.outcome_json.as_deref().ok_or_else(malformed)?;
                let outcome = StoredOutcome::decode(outcome_json)?;
                if outcome.kind() != kind {
                    return Err(Error::corrupt(
                        "a stored request outcome does not match its state",
                    ));
                }
                Ok(outcome.into_state(at))
            }
        }
    }
}

/// The settled outcome a request row holds in `outcome_json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum StoredOutcome {
    Answered {
        by: AnsweredBy,
        answer: RequestAnswer,
    },
    Withdrawn {
        reason: Withdrawal,
    },
}

impl StoredOutcome {
    const fn kind(&self) -> &'static str {
        match self {
            Self::Answered { .. } => "answered",
            Self::Withdrawn { .. } => "withdrawn",
        }
    }

    pub(super) fn encode(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(Error::from)
    }

    fn decode(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|error| {
            Error::corrupt(format_args!(
                "a stored request outcome is malformed: {error}"
            ))
        })
    }

    fn into_state(self, at: i64) -> RequestState {
        match self {
            Self::Answered { by, answer } => RequestState::Answered { at, by, answer },
            Self::Withdrawn { reason } => RequestState::Withdrawn { at, reason },
        }
    }
}

/// A request that stopped waiting: its outcome and settlement time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SettledRequest {
    at: i64,
    outcome: StoredOutcome,
}

impl SettledRequest {
    fn state(&self) -> RequestState {
        self.outcome.clone().into_state(self.at)
    }

    /// Saves this settled outcome as `thread`'s request `id`, which was
    /// pending: its thread no longer shows it, and its task stops waiting.
    async fn save(&self, tx: &mut Tx, thread: ThreadId, id: HarnessRequestId) -> Result<(), Error> {
        let id_key = id.stored();
        let kind = self.outcome.kind();
        let at = self.at;
        let outcome_json = self.outcome.encode()?;
        sqlx::query!(
            "UPDATE run_requests SET state_kind = ?2, settled_at = ?3, outcome_json = ?4
             WHERE id = ?1",
            id_key,
            kind,
            at,
            outcome_json,
        )
        .execute(&mut **tx)
        .await?;
        tx.dirty.run(thread);
        Ok(())
    }
}

async fn read_request(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<StoredRequest>, Error> {
    let id_key = id.stored();
    let thread_key = thread.stored();
    let row = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body_json, state_kind, settled_at, outcome_json
         FROM run_requests WHERE id = ?1 AND thread = ?2",
        id_key,
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    row.map(RequestRow::decode).transpose()
}

pub(in crate::workspace) async fn request_state(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<RequestState>, Error> {
    let id_key = id.stored();
    let thread_key = thread.stored();
    let row = sqlx::query_as!(
        StoredState,
        "SELECT state_kind AS kind, settled_at, outcome_json
         FROM run_requests WHERE id = ?1 AND thread = ?2",
        id_key,
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    row.map(StoredState::decode).transpose()
}

/// Records a reply channel that closed. At settlement, pending questions
/// instead take the run's withdrawal reason.
pub(in crate::workspace) async fn withdraw_gone(
    tx: &mut Tx,
    thread: ThreadId,
    id: HarnessRequestId,
    include_pending: bool,
) -> Result<(), Error> {
    let was_pending = matches!(
        request_state(tx, thread, id).await?,
        Some(RequestState::Pending)
    );
    let id_key = id.stored();
    let thread_key = thread.stored();
    let at = now();
    let outcome = StoredOutcome::Withdrawn {
        reason: Withdrawal::Harness,
    };
    let kind = outcome.kind();
    let outcome_json = outcome.encode()?;
    let include_pending_value = include_pending;
    let changed = sqlx::query!(
        "UPDATE run_requests SET state_kind = ?2, settled_at = ?3, outcome_json = ?4
         WHERE id = ?1 AND thread = ?5
           AND (state_kind = 'answered' OR (?6 AND state_kind = 'pending'))",
        id_key,
        kind,
        at,
        outcome_json,
        thread_key,
        include_pending_value,
    )
    .execute(&mut **tx)
    .await?
    .rows_affected();
    // An answered request was already off the thread's state.
    if changed != 0 && was_pending {
        tx.dirty.run(thread);
    }
    Ok(())
}

pub(super) async fn pending_requests(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<StoredRequest>, Error> {
    pending_rows(db, thread, None, None, i64::MAX).await
}

/// The oldest question still open on `thread`, optionally restricted to `run`.
pub(super) async fn first_pending(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: Option<RunId>,
) -> Result<Option<StoredRequest>, Error> {
    Ok(pending_rows(db, thread, run, None, 1).await?.pop())
}

async fn pending_rows(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: Option<RunId>,
    after: Option<HarnessRequestId>,
    limit: i64,
) -> Result<Vec<StoredRequest>, Error> {
    let thread_key = thread.stored();
    let run_key = run.map(StoredId::stored);
    let after_key = after.map(StoredId::stored);
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body_json, state_kind, settled_at, outcome_json
         FROM run_requests
         WHERE thread = ?1 AND state_kind = 'pending'
           AND (?2 IS NULL OR run = ?2) AND (?3 IS NULL OR id > ?3)
         ORDER BY id LIMIT ?4",
        thread_key,
        run_key,
        after_key,
        limit,
    )
    .fetch_all(&mut *db)
    .await?;
    RequestRow::decode_all(rows)
}

pub(in crate::workspace) async fn insert_request(
    tx: &mut Tx,
    thread: ThreadId,
    run: RunId,
    body: RequestBody,
) -> Result<StoredRequest, Error> {
    let request = RunRequest {
        id: HarnessRequestId::new(),
        thread,
        run,
        created_at: now(),
        body,
        state: RequestState::Pending,
    };
    let request_key = request.id.stored();
    let thread_key = thread.stored();
    let run_key = run.stored();
    let request_created_at = request.created_at;
    let body_json = serde_json::to_string(&request.body).map_err(Error::from)?;
    sqlx::query!(
        "INSERT INTO run_requests (id, thread, run, created_at, body_json, state_kind)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending')",
        request_key,
        thread_key,
        run_key,
        request_created_at,
        body_json,
    )
    .execute(&mut **tx)
    .await?;
    tx.dirty.run(thread);
    Ok(request)
}

/// Settles every pending request of `thread` as answered by `by` with
/// `answer`.
#[cfg(feature = "test-util")]
pub(in crate::workspace) async fn answer_pending(
    tx: &mut Tx,
    thread: ThreadId,
    by: AnsweredBy,
    answer: RequestAnswer,
) -> Result<(), Error> {
    let thread_key = thread.stored();
    let ids: Vec<Vec<u8>> = sqlx::query_scalar!(
        "SELECT id FROM run_requests WHERE thread = ?1 AND state_kind = 'pending'",
        thread_key,
    )
    .fetch_all(&mut **tx)
    .await?;
    let settled = SettledRequest {
        at: now(),
        outcome: StoredOutcome::Answered { by, answer },
    };
    for id in ids {
        settled
            .save(tx, thread, HarnessRequestId::from_stored(&id)?)
            .await?;
    }
    Ok(())
}

/// Withdraws the pending requests of `run`, or of every run, and returns the
/// threads that had one.
pub(in crate::workspace) async fn withdraw_pending(
    tx: &mut Tx,
    run: Option<RunId>,
    reason: Withdrawal,
) -> Result<Vec<ThreadId>, Error> {
    let run_key = run.map(StoredId::stored);
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body_json, state_kind, settled_at, outcome_json
         FROM run_requests
         WHERE state_kind = 'pending' AND (?1 IS NULL OR run = ?1)",
        run_key,
    )
    .fetch_all(&mut **tx)
    .await?;
    let pending = RequestRow::decode_all(rows)?;
    let at = now();
    let mut threads = Vec::new();
    for request in pending {
        let Ok(settled) = decide(
            &request.state,
            &request.body,
            Asker { parent: None },
            Command::Withdraw(reason),
            at,
        ) else {
            continue;
        };
        settled.save(tx, request.thread, request.id).await?;
        if !threads.contains(&request.thread) {
            threads.push(request.thread);
        }
    }
    Ok(threads)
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

/// The request's next settled state.
///
/// # Errors
/// When the request no longer waits, the answerer may not answer it, or the
/// answer does not fit the request.
fn decide(
    state: &RequestState,
    body: &RequestBody,
    asker: Asker,
    command: Command,
    now: i64,
) -> Result<SettledRequest, Rejection> {
    if *state != RequestState::Pending {
        return Err(Rejection::Settled);
    }
    let (by, answer) = match command {
        Command::Withdraw(reason) => {
            return Ok(SettledRequest {
                at: now,
                outcome: StoredOutcome::Withdrawn { reason },
            });
        }
        Command::Answer { by, answer } => (by, answer),
    };
    if let AnsweredBy::Agent(thread) = by
        && asker.parent != Some(thread)
    {
        return Err(Rejection::NotAllowed);
    }
    match (body, &answer) {
        (RequestBody::Question { .. } | RequestBody::Url { .. }, RequestAnswer::Decline) => {}
        (RequestBody::Url { .. }, RequestAnswer::Accept { fields }) => {
            if !fields.is_empty() {
                return Err(Rejection::InvalidAnswer(
                    "a url confirmation accepts no fields",
                ));
            }
        }
        (RequestBody::Question { fields: form, .. }, RequestAnswer::Accept { fields }) => {
            for (name, value) in fields {
                let field = form
                    .iter()
                    .find(|field| field.name == *name)
                    .ok_or(Rejection::InvalidAnswer("a field is not in the form"))?;
                if !field.accepts(value) {
                    return Err(Rejection::InvalidAnswer(
                        "a field contains an invalid value",
                    ));
                }
            }
            if form
                .iter()
                .any(|field| field.required && !fields.contains_key(&field.name))
            {
                return Err(Rejection::InvalidAnswer("a required field is missing"));
            }
        }
    }
    Ok(SettledRequest {
        at: now,
        outcome: StoredOutcome::Answered { by, answer },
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
            .write(move |mut tx| async move {
                withdraw_gone(&mut tx, thread, id, true).await?;
                tx.commit(())
            })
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
            .write(move |mut tx| async move {
                if runs::status(&mut tx, thread, run).await? != Some(RunStatus::Running)
                    || runs::stop_requested(&mut tx, run).await?
                    || runs::steer_requested(&mut tx, run).await?
                {
                    return tx.commit(None);
                }
                let watched = runs::Watched::of(tx.is_watched(thread));
                let request = insert_request(&mut tx, thread, run, body).await?;
                threads::touch(&mut tx, thread, |current| {
                    threads::on_request(current, watched)
                })
                .await?;
                tx.commit(Some(request.id))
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
        let lookahead = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let requests = self
            .db
            .read(async move |db| {
                threads::require_thread(db, thread).await?;
                pending_rows(db, thread, None, after, lookahead).await
            })
            .await?;
        let (requests, next) = threads::request_page(requests, limit, limits::PAGE_WIRE_BYTES);
        Ok(RequestPage { requests, next })
    }

    /// Reads the oldest local question with its complete body for delegation.
    pub(crate) async fn delegated_question(
        &self,
        thread: ThreadId,
        run: Option<RunId>,
    ) -> Result<Option<StoredRequest>, Error> {
        let question = self
            .db
            .read(async move |db| {
                threads::require_thread(db, thread).await?;
                first_pending(db, thread, run).await
            })
            .await?;
        if let Some(question) = &question {
            crate::rpc::whole(
                "request body",
                serialized_len(&question.body) as u64,
                limits::REQUEST_BODY_BYTES,
            )?;
        }
        Ok(question)
    }

    /// Reads the complete question on its owning environment within the
    /// caller's limit.
    pub(crate) async fn request_body(
        &self,
        input: viz_protocol::ReadRequestBody,
    ) -> Result<RequestBody, Error> {
        let limit = crate::rpc::bounded(limits::REQUEST_BODY_BYTES, input.max_bytes);
        let request = self
            .db
            .read(async move |db| {
                read_request(db, input.thread, input.request)
                    .await?
                    .ok_or_else(|| {
                        Error::not_found(format!(
                            "no request {} in thread {}",
                            input.request, input.thread
                        ))
                    })
            })
            .await?;
        let body = request.body;
        crate::rpc::whole("request body", serialized_len(&body) as u64, limit)?;
        Ok(body)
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
        authority: Option<crate::rpc::AgentAuthority>,
    ) -> Result<AnsweredRequest, Error> {
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move { workspace.apply_answer(input, by, from, authority).await })
            .await
            .map_err(Error::worker("answer"))?
    }

    async fn apply_answer(
        self: &Arc<Self>,
        input: AnswerRequest,
        by: AnsweredBy,
        from: Option<String>,
        authority: Option<crate::rpc::AgentAuthority>,
    ) -> Result<AnsweredRequest, Error> {
        let AnswerRequest {
            thread,
            request: id,
            answer,
            ..
        } = input;
        let request = self
            .db
            .write(move |mut tx| async move {
                if let Some(authority) = authority {
                    authority.authorize(&mut tx).await?;
                }
                let mut request = read_request(&mut tx, thread, id).await?.ok_or_else(|| {
                    Error::not_found(format!("no request {id} in thread {thread}"))
                })?;
                let binding = StoredThread::require(&mut tx, thread).await?.into_binding();
                let asker = Asker {
                    parent: binding
                        .parent
                        .filter(|_| binding.parent_environment == from),
                };
                let settled = decide(
                    &request.state,
                    &request.body,
                    asker,
                    Command::Answer { by, answer },
                    now(),
                )?;
                settled.save(&mut tx, thread, request.id).await?;
                request.state = settled.state();
                tx.commit(request)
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
