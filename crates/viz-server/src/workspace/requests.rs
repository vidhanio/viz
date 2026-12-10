//! Questions: the durable request rows, answer rules, and the turn-owned
//! reply channels that deliver committed answers.

use std::{
    collections::{BTreeMap, HashMap},
    future::poll_fn,
    sync::Arc,
    task::Poll,
    time::Duration,
};

use sqlx::SqliteConnection;
use tokio::{sync::oneshot, time::Instant};
use viz_protocol::{
    AnswerRequest, AnsweredBy, AnsweredRequest, FieldKind, FieldOption, FormValue,
    HarnessRequestId, QuestionField, RequestAnswer, RequestBody, RequestBodyView, RequestPage,
    RequestState, RunId, RunRequest, RunStatus, ThreadId, Withdrawal, limits,
};

use super::{
    Workspace, now, runs,
    threads::{self, StoredThread},
    transcript::serialized_len,
};
use crate::{error::Error, workspace::StoredId};

/// The flat columns of a `run_requests` row, before its fields and answer
/// are read.
#[derive(Debug, sqlx::FromRow)]
struct RequestRow {
    id: Vec<u8>,
    thread: Vec<u8>,
    run: Vec<u8>,
    created_at: i64,
    body_kind: String,
    body_message: String,
    state_kind: String,
    settled_at: Option<i64>,
    answered_by: Option<String>,
    answered_by_thread: Option<Vec<u8>>,
    answer_kind: Option<String>,
    withdrawal_reason: Option<String>,
    body_url: Option<String>,
    body_elicitation_id: Option<String>,
}

impl RequestRow {
    async fn decode(self, db: &mut SqliteConnection) -> Result<RunRequest, Error> {
        let id = HarnessRequestId::from_stored(&self.id)?;
        let body = match self.body_kind.as_str() {
            "question" => RequestBody::Question {
                message: self.body_message,
                fields: fields(db, id).await?,
            },
            "url" => RequestBody::Url {
                message: self.body_message,
                url: self
                    .body_url
                    .ok_or_else(|| Error::corrupt("a url request lacks its url"))?,
                elicitation_id: self
                    .body_elicitation_id
                    .ok_or_else(|| Error::corrupt("a url request lacks its elicitation_id"))?,
            },
            other => return Err(Error::corrupt(format_args!("unknown request body {other}"))),
        };
        let state = StateColumns {
            kind: self.state_kind,
            settled_at: self.settled_at,
            answered_by: self.answered_by,
            answered_by_thread: self.answered_by_thread,
            answer_kind: self.answer_kind,
            withdrawal_reason: self.withdrawal_reason,
        }
        .decode(db, id)
        .await?;
        Ok(RunRequest {
            id,
            thread: ThreadId::from_stored(&self.thread)?,
            run: RunId::from_stored(&self.run)?,
            created_at: self.created_at,
            body: RequestBodyView::Inline(body),
            state,
        })
    }
}

async fn decode_all(
    db: &mut SqliteConnection,
    rows: Vec<RequestRow>,
) -> Result<Vec<RunRequest>, Error> {
    let mut requests = Vec::with_capacity(rows.len());
    for row in rows {
        requests.push(row.decode(db).await?);
    }
    Ok(requests)
}

/// A request's state as its row's columns hold it; an accepted answer's
/// values are `run_request_answers`.
#[derive(Debug)]
struct StateColumns {
    kind: String,
    settled_at: Option<i64>,
    answered_by: Option<String>,
    answered_by_thread: Option<Vec<u8>>,
    answer_kind: Option<String>,
    withdrawal_reason: Option<String>,
}

impl StateColumns {
    async fn decode(
        self,
        db: &mut SqliteConnection,
        request: HarnessRequestId,
    ) -> Result<RequestState, Error> {
        let malformed = || Error::corrupt("a stored request state is malformed");
        match self.kind.as_str() {
            "pending" => Ok(RequestState::Pending),
            "answered" => {
                let by = match (self.answered_by.as_deref(), self.answered_by_thread) {
                    (Some("user"), None) => AnsweredBy::User,
                    (Some("agent"), Some(thread)) => {
                        AnsweredBy::Agent(ThreadId::from_stored(&thread)?)
                    }
                    _ => return Err(malformed()),
                };
                let answer = match self.answer_kind.as_deref() {
                    Some("accept") => RequestAnswer::Accept {
                        fields: answers(db, request).await?,
                    },
                    Some("decline") => RequestAnswer::Decline,
                    _ => return Err(malformed()),
                };
                Ok(RequestState::Answered {
                    at: self.settled_at.ok_or_else(malformed)?,
                    by,
                    answer,
                })
            }
            "withdrawn" => Ok(RequestState::Withdrawn {
                at: self.settled_at.ok_or_else(malformed)?,
                reason: withdrawal(self.withdrawal_reason.as_deref().ok_or_else(malformed)?)?,
            }),
            other => Err(Error::corrupt(format_args!(
                "unknown request state {other}"
            ))),
        }
    }
}

const fn withdrawal_name(reason: Withdrawal) -> &'static str {
    match reason {
        Withdrawal::Cancelled => "cancelled",
        Withdrawal::Steered => "steered",
        Withdrawal::Harness => "harness",
        Withdrawal::TurnEnded => "turn_ended",
        Withdrawal::Restarted => "restarted",
    }
}

fn withdrawal(name: &str) -> Result<Withdrawal, Error> {
    Ok(match name {
        "cancelled" => Withdrawal::Cancelled,
        "steered" => Withdrawal::Steered,
        "harness" => Withdrawal::Harness,
        "turn_ended" => Withdrawal::TurnEnded,
        "restarted" => Withdrawal::Restarted,
        other => return Err(Error::corrupt(format_args!("unknown withdrawal {other}"))),
    })
}

const fn field_kind_name(kind: FieldKind) -> &'static str {
    match kind {
        FieldKind::Text => "text",
        FieldKind::Integer => "integer",
        FieldKind::Number => "number",
        FieldKind::Boolean => "boolean",
        FieldKind::Choices => "choices",
        FieldKind::Unsupported => "unsupported",
    }
}

fn field_kind(name: &str) -> Result<FieldKind, Error> {
    Ok(match name {
        "text" => FieldKind::Text,
        "integer" => FieldKind::Integer,
        "number" => FieldKind::Number,
        "boolean" => FieldKind::Boolean,
        "choices" => FieldKind::Choices,
        "unsupported" => FieldKind::Unsupported,
        other => return Err(Error::corrupt(format_args!("unknown field kind {other}"))),
    })
}

fn position(index: usize) -> Result<i64, Error> {
    i64::try_from(index).map_err(Error::corrupt)
}

/// The fields of question `request`, in the harness's order.
async fn fields(
    db: &mut SqliteConnection,
    request: HarnessRequestId,
) -> Result<Vec<QuestionField>, Error> {
    let request_key = request.stored();
    let mut fields = sqlx::query!(
        "SELECT name, title, description, required, kind FROM run_request_fields
         WHERE request = ?1 ORDER BY position",
        request_key,
    )
    .fetch_all(&mut *db)
    .await?
    .into_iter()
    .map(|row| {
        Ok(QuestionField {
            name: row.name,
            title: row.title,
            description: row.description,
            required: row.required != 0,
            kind: field_kind(&row.kind)?,
            options: Vec::new(),
        })
    })
    .collect::<Result<Vec<_>, Error>>()?;
    let options = sqlx::query!(
        "SELECT field_position, value, label, description FROM run_request_field_options
         WHERE request = ?1 ORDER BY field_position, position",
        request_key,
    )
    .fetch_all(&mut *db)
    .await?;
    for row in options {
        usize::try_from(row.field_position)
            .ok()
            .and_then(|index| fields.get_mut(index))
            .ok_or_else(|| Error::corrupt("a field option belongs to no field"))?
            .options
            .push(FieldOption {
                value: row.value,
                label: row.label,
                description: row.description,
            });
    }
    Ok(fields)
}

async fn save_fields(
    db: &mut SqliteConnection,
    request: HarnessRequestId,
    fields: &[QuestionField],
) -> Result<(), Error> {
    let request_key = request.stored();
    for (field_index, field) in fields.iter().enumerate() {
        let field_position = position(field_index)?;
        let kind = field_kind_name(field.kind);
        sqlx::query!(
            "INSERT INTO run_request_fields (request, position, name, title, description,
                required, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            request_key,
            field_position,
            field.name,
            field.title,
            field.description,
            field.required,
            kind,
        )
        .execute(&mut *db)
        .await?;
        for (index, option) in field.options.iter().enumerate() {
            let option_position = position(index)?;
            sqlx::query!(
                "INSERT INTO run_request_field_options (request, field_position, position, value,
                    label, description)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                request_key,
                field_position,
                option_position,
                option.value,
                option.label,
                option.description,
            )
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
}

/// The values of request `request`'s accepted answer, by field.
async fn answers(
    db: &mut SqliteConnection,
    request: HarnessRequestId,
) -> Result<BTreeMap<String, FormValue>, Error> {
    let request_key = request.stored();
    let rows = sqlx::query!(
        "SELECT field, kind, value_boolean, value_number, value_text FROM run_request_answers
         WHERE request = ?1",
        request_key,
    )
    .fetch_all(&mut *db)
    .await?;
    let mut answers = BTreeMap::new();
    for row in rows {
        let malformed =
            || Error::corrupt(format_args!("a stored {} answer is malformed", row.kind));
        let value = match row.kind.as_str() {
            "boolean" => FormValue::Boolean(row.value_boolean.ok_or_else(malformed)? != 0),
            "number" => FormValue::Number(
                row.value_number
                    .as_deref()
                    .ok_or_else(malformed)?
                    .parse::<serde_json::Number>()
                    .map_err(Error::corrupt)?
                    .into(),
            ),
            "text" => FormValue::Text(row.value_text.ok_or_else(malformed)?),
            "choices" => FormValue::Choices(
                sqlx::query_scalar!(
                    "SELECT value FROM run_request_answer_choices
                     WHERE request = ?1 AND field = ?2 ORDER BY position",
                    request_key,
                    row.field,
                )
                .fetch_all(&mut *db)
                .await?,
            ),
            other => return Err(Error::corrupt(format_args!("unknown answer kind {other}"))),
        };
        answers.insert(row.field, value);
    }
    Ok(answers)
}

async fn save_answers(
    db: &mut SqliteConnection,
    request: HarnessRequestId,
    answers: &BTreeMap<String, FormValue>,
) -> Result<(), Error> {
    let request_key = request.stored();
    for (field, value) in answers {
        let (kind, boolean, number, text) = match value {
            FormValue::Boolean(value) => ("boolean", Some(*value), None, None),
            FormValue::Number(value) => ("number", None, Some(value.to_string()), None),
            FormValue::Text(value) => ("text", None, None, Some(value.as_str())),
            FormValue::Choices(_) => ("choices", None, None, None),
        };
        sqlx::query!(
            "INSERT INTO run_request_answers (request, field, kind, value_boolean, value_number,
                value_text)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            request_key,
            field,
            kind,
            boolean,
            number,
            text,
        )
        .execute(&mut *db)
        .await?;
        let FormValue::Choices(choices) = value else {
            continue;
        };
        for (index, choice) in choices.iter().enumerate() {
            let choice_position = position(index)?;
            sqlx::query!(
                "INSERT INTO run_request_answer_choices (request, field, position, value)
                 VALUES (?1, ?2, ?3, ?4)",
                request_key,
                field,
                choice_position,
                choice,
            )
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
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
        "SELECT id, thread, run, created_at, body_kind, body_message, state_kind, settled_at,
                answered_by, answered_by_thread, answer_kind, withdrawal_reason, body_url,
                body_elicitation_id
         FROM run_requests WHERE id = ?1 AND thread = ?2",
        id_key,
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    match row {
        Some(row) => Ok(Some(row.decode(db).await?)),
        None => Ok(None),
    }
}

pub(in crate::workspace) async fn request_state(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
) -> Result<Option<RequestState>, Error> {
    let id_key = id.stored();
    let thread_key = thread.stored();
    let row = sqlx::query_as!(
        StateColumns,
        "SELECT state_kind AS kind, settled_at, answered_by, answered_by_thread, answer_kind,
                withdrawal_reason
         FROM run_requests WHERE id = ?1 AND thread = ?2",
        id_key,
        thread_key,
    )
    .fetch_optional(&mut *db)
    .await?;
    match row {
        Some(row) => Ok(Some(row.decode(db, id).await?)),
        None => Ok(None),
    }
}

/// Records a reply channel that closed. At settlement, pending questions
/// instead take the run's withdrawal reason.
pub(in crate::workspace) async fn withdraw_gone(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: HarnessRequestId,
    include_pending: bool,
) -> Result<(), Error> {
    let id_key = id.stored();
    let thread_key = thread.stored();
    let at = now();
    let reason = withdrawal_name(Withdrawal::Harness);
    let include_pending_value = include_pending;
    let withdrawn = sqlx::query!(
        "UPDATE run_requests SET state_kind = 'withdrawn', settled_at = ?3, answered_by = NULL,
            answered_by_thread = NULL, answer_kind = NULL, withdrawal_reason = ?4
         WHERE id = ?1 AND thread = ?2
           AND (state_kind = 'answered' OR (?5 AND state_kind = 'pending'))",
        id_key,
        thread_key,
        at,
        reason,
        include_pending_value,
    )
    .execute(&mut *db)
    .await?
    .rows_affected();
    if withdrawn != 0 {
        sqlx::query!("DELETE FROM run_request_answers WHERE request = ?1", id_key)
            .execute(db)
            .await?;
    }
    Ok(())
}

pub(in crate::workspace) async fn pending_requests(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<RunRequest>, Error> {
    let thread_key = thread.stored();
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body_kind, body_message, state_kind, settled_at,
                answered_by, answered_by_thread, answer_kind, withdrawal_reason, body_url,
                body_elicitation_id
         FROM run_requests
         WHERE thread = ?1 AND state_kind = 'pending' ORDER BY id",
        thread_key,
    )
    .fetch_all(&mut *db)
    .await?;
    decode_all(db, rows).await
}

/// The oldest question still open on `thread`, or on its run `run`, as a
/// page would carry it: a body too large for one frame is deferred.
pub(in crate::workspace) async fn first_pending(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: Option<RunId>,
) -> Result<Option<RunRequest>, Error> {
    let open = pending_requests(db, thread)
        .await?
        .into_iter()
        .filter(|request| run.is_none_or(|run| request.run == run));
    let (mut page, _) = threads::request_page(open.collect(), 1, limits::PAGE_WIRE_BYTES);
    Ok(page.pop())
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
    let thread_key = thread.stored();
    let after_key = after.map(StoredId::stored);
    let limit_value = limit;
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body_kind, body_message, state_kind, settled_at,
                answered_by, answered_by_thread, answer_kind, withdrawal_reason, body_url,
                body_elicitation_id
         FROM run_requests
         WHERE thread = ?1 AND state_kind = 'pending' AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT ?3",
        thread_key,
        after_key,
        limit_value,
    )
    .fetch_all(&mut *db)
    .await?;
    decode_all(db, rows).await
}

/// Writes the state `request` moved to from pending.
pub(in crate::workspace) async fn save_request_state(
    db: &mut SqliteConnection,
    request: &RunRequest,
) -> Result<(), Error> {
    let request_key = request.id.stored();
    let (kind, settled_at, answered_by, answered_by_thread, answer, withdrawal) =
        match &request.state {
            RequestState::Pending => ("pending", None, None, None, None, None),
            RequestState::Answered { at, by, answer } => {
                let (by, thread) = match by {
                    AnsweredBy::User => ("user", None),
                    AnsweredBy::Agent(thread) => ("agent", Some(thread.stored())),
                };
                ("answered", Some(*at), Some(by), thread, Some(answer), None)
            }
            RequestState::Withdrawn { at, reason } => (
                "withdrawn",
                Some(*at),
                None,
                None,
                None,
                Some(withdrawal_name(*reason)),
            ),
        };
    let answer_kind = answer.map(|answer| match answer {
        RequestAnswer::Accept { .. } => "accept",
        RequestAnswer::Decline => "decline",
    });
    sqlx::query!(
        "UPDATE run_requests SET state_kind = ?2, settled_at = ?3, answered_by = ?4,
            answered_by_thread = ?5, answer_kind = ?6, withdrawal_reason = ?7
         WHERE id = ?1",
        request_key,
        kind,
        settled_at,
        answered_by,
        answered_by_thread,
        answer_kind,
        withdrawal,
    )
    .execute(&mut *db)
    .await?;
    sqlx::query!(
        "DELETE FROM run_request_answers WHERE request = ?1",
        request_key
    )
    .execute(&mut *db)
    .await?;
    if let Some(RequestAnswer::Accept { fields }) = answer {
        save_answers(db, request.id, fields).await?;
    }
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
    let (body_kind, message, url, elicitation_id, fields) = match inline_body(&request)? {
        RequestBody::Question { message, fields } => (
            "question",
            message.as_str(),
            None,
            None,
            Some(fields.as_slice()),
        ),
        RequestBody::Url {
            message,
            url,
            elicitation_id,
        } => (
            "url",
            message.as_str(),
            Some(url.as_str()),
            Some(elicitation_id.as_str()),
            None,
        ),
    };
    let request_key = request.id.stored();
    let thread_key = thread.stored();
    let run_key = run.stored();
    let request_created_at = request.created_at;
    sqlx::query!(
        "INSERT INTO run_requests (id, thread, run, created_at, body_kind, body_message,
            state_kind, body_url, body_elicitation_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)",
        request_key,
        thread_key,
        run_key,
        request_created_at,
        body_kind,
        message,
        url,
        elicitation_id,
    )
    .execute(&mut *db)
    .await?;
    if let Some(fields) = fields {
        save_fields(db, request.id, fields).await?;
    }
    Ok(request)
}

/// Withdraws the pending requests of `run`, or of every run, and returns the
/// threads that had one.
pub(in crate::workspace) async fn withdraw_pending(
    db: &mut SqliteConnection,
    run: Option<RunId>,
    reason: Withdrawal,
) -> Result<Vec<ThreadId>, Error> {
    let run_key = run.map(StoredId::stored);
    let rows = sqlx::query_as!(
        RequestRow,
        "SELECT id, thread, run, created_at, body_kind, body_message, state_kind, settled_at,
                answered_by, answered_by_thread, answer_kind, withdrawal_reason, body_url,
                body_elicitation_id
         FROM run_requests
         WHERE state_kind = 'pending' AND (?1 IS NULL OR run = ?1)",
        run_key,
    )
    .fetch_all(&mut *db)
    .await?;
    let pending = decode_all(db, rows).await?;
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
        let body = inline_body(&request)?.clone();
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
