//! Persisted harness question requests.

use toasty::{Executor, Json, Model};
use viz_protocol::{
    HarnessRequestId, RequestBody, RequestState, RunId, RunRequest, ThreadId, Withdrawal,
};

use super::now;
use crate::{
    error::Error,
    workspace::decisions::requests::{self, Command},
};

#[derive(Debug, Model)]
#[table = "run_requests"]
pub(in crate::workspace) struct StoredRequest {
    #[key]
    id: Vec<u8>,
    thread: Vec<u8>,
    run: Vec<u8>,
    created_at: i64,
    #[column(type = text)]
    body: Json<RequestBody>,
    #[column(type = text)]
    state: Json<RequestState>,
    pending: bool,
}

impl StoredRequest {
    pub(in crate::workspace) async fn read(
        db: &mut dyn Executor,
        thread: ThreadId,
        id: HarnessRequestId,
    ) -> Result<Option<RunRequest>, Error> {
        Self::filter_by_id(id.as_uuid().as_bytes().to_vec())
            .filter(
                Self::fields()
                    .thread()
                    .eq(thread.as_uuid().as_bytes().to_vec()),
            )
            .first()
            .exec(db)
            .await?
            .map(Self::into_request)
            .transpose()
    }

    fn into_request(self) -> Result<RunRequest, Error> {
        Ok(RunRequest {
            id: HarnessRequestId::from_uuid(
                uuid::Uuid::from_slice(&self.id).map_err(Error::corrupt)?,
            ),
            thread: ThreadId::from_uuid(
                uuid::Uuid::from_slice(&self.thread).map_err(Error::corrupt)?,
            ),
            run: RunId::from_uuid(uuid::Uuid::from_slice(&self.run).map_err(Error::corrupt)?),
            created_at: self.created_at,
            body: self.body.0,
            state: self.state.0,
        })
    }

    pub(in crate::workspace) async fn pending(
        db: &mut dyn Executor,
        thread: ThreadId,
    ) -> Result<Vec<RunRequest>, Error> {
        let fields = Self::fields();
        Self::filter(
            fields
                .thread()
                .eq(thread.as_uuid().as_bytes().to_vec())
                .and(fields.pending().eq(true)),
        )
        .order_by(fields.id().asc())
        .exec(db)
        .await?
        .into_iter()
        .map(Self::into_request)
        .collect()
    }

    pub(in crate::workspace) async fn save_state(
        db: &mut dyn Executor,
        request: &RunRequest,
    ) -> Result<(), Error> {
        Self::filter_by_id(request.id.as_uuid().as_bytes().to_vec())
            .update()
            .state(Json(request.state.clone()))
            .exec(db)
            .await?;
        Ok(())
    }
}

/// SQLite generates `pending` from the inserted request state.
pub(in crate::workspace) async fn insert_request(
    db: &mut dyn Executor,
    thread: ThreadId,
    run: RunId,
    body: RequestBody,
) -> Result<RunRequest, Error> {
    let id = HarnessRequestId::new();
    let created_at = now();
    let state = RequestState::Pending;
    toasty::sql::statement(
        "INSERT INTO run_requests (id, thread, run, created_at, body, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(id.as_uuid().as_bytes().to_vec())
    .bind(thread.as_uuid().as_bytes().to_vec())
    .bind(run.as_uuid().as_bytes().to_vec())
    .bind(created_at)
    .bind(super::json(&body)?)
    .bind(super::json(&state)?)
    .exec(db)
    .await?;
    Ok(RunRequest {
        id,
        thread,
        run,
        created_at,
        body,
        state,
    })
}

pub(in crate::workspace) async fn withdraw_pending(
    db: &mut dyn Executor,
    run: Option<RunId>,
    reason: Withdrawal,
) -> Result<Vec<ThreadId>, Error> {
    let fields = StoredRequest::fields();
    let mut query = StoredRequest::filter(fields.pending().eq(true));
    if let Some(run) = run {
        query = query.filter(fields.run().eq(run.as_uuid().as_bytes().to_vec()));
    }
    let at = now();
    let mut threads = Vec::new();
    for record in query.exec(db).await? {
        let mut request = record.into_request()?;
        if let Ok(state) = requests::decide(
            &request.state,
            &request.body,
            requests::Asker { parent: None },
            Command::Withdraw(reason),
            at,
        ) {
            request.state = state;
            StoredRequest::save_state(db, &request).await?;
            if !threads.contains(&request.thread) {
                threads.push(request.thread);
            }
        }
    }
    Ok(threads)
}
