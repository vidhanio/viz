//! Harness requests and the access modes chosen for threads and projects.

use toasty::{Executor, Json, Model};
use viz_protocol::{
    Access, AccessMode, HarnessRequestId, RequestBody, RequestState, RunId, RunRequest, ThreadId,
    Withdrawal,
};

use super::{
    super::sql::{Conn, Row, exec, row, rows},
    from_json, json, now,
    threads::StoredThread,
};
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

#[derive(Debug, Model)]
#[table = "project_access"]
#[key(project, harness)]
pub(in crate::workspace) struct StoredProjectAccess {
    project: String,
    harness: String,
    #[column(type = text)]
    access: Json<AccessMode>,
}

pub(in crate::workspace) async fn read_chosen_access(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<(Option<AccessMode>, Option<AccessMode>), Error> {
    let fields = StoredThread::fields();
    let (chosen, project, harness) =
        StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
            .select((fields.access(), fields.project(), fields.harness()))
            .first()
            .exec(db)
            .await?
            .ok_or(Error::NoThread(thread))?;
    let project = if let Some(project) = project {
        StoredProjectAccess::filter_by_project_and_harness(project, harness)
            .select(StoredProjectAccess::fields().access())
            .first()
            .exec(db)
            .await?
            .map(|mode| mode.0)
    } else {
        None
    };
    Ok((chosen.map(|mode| mode.0), project))
}

const COLUMNS: &str = "id, thread, run, created_at, body, state";

fn decode(mut row: Row) -> Result<RunRequest, Error> {
    Ok(RunRequest {
        id: row.id(0)?,
        thread: row.id(1)?,
        run: row.id(2)?,
        created_at: row.i64(3)?,
        body: from_json(&row.str(4)?)?,
        state: from_json(&row.str(5)?)?,
    })
}

/// Records a request that waits for an answer.
pub(in crate::workspace) fn insert_request(
    db: &Conn,
    thread: ThreadId,
    run: RunId,
    body: &RequestBody,
) -> Result<RunRequest, Error> {
    let created_at = now();
    let row = row(
        db,
        "INSERT INTO run_requests (id, thread, run, created_at, body, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        RETURNING id",
        [
            HarnessRequestId::new().into(),
            thread.into(),
            run.into(),
            created_at.into(),
            json(body)?.into(),
            json(&RequestState::Pending)?.into(),
        ],
    )?
    .expect("request INSERT RETURNING yielded one row");
    Ok(RunRequest {
        id: row.id(0)?,
        thread,
        run,
        created_at,
        body: body.clone(),
        state: RequestState::Pending,
    })
}

pub(in crate::workspace) fn save_request(db: &Conn, request: &RunRequest) -> Result<(), Error> {
    exec(
        db,
        "UPDATE run_requests SET state = ?2 WHERE id = ?1",
        [request.id.into(), json(&request.state)?.into()],
    )?;
    Ok(())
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

/// Withdraws the waiting requests of one run, or of every run, and returns
/// the threads they belonged to.
pub(in crate::workspace) fn withdraw_requests(
    db: &Conn,
    run: Option<RunId>,
    reason: Withdrawal,
) -> Result<Vec<ThreadId>, Error> {
    let pending = rows(
        db,
        &format!("SELECT {COLUMNS} FROM run_requests WHERE pending AND (?1 IS NULL OR run = ?1)"),
        [run.into()],
    )?
    .map(decode)
    .collect::<Result<Vec<_>, Error>>()?;
    let at = now();
    let mut threads = Vec::new();
    for mut request in pending {
        let asker = requests::Asker { parent: None };
        if let Ok(state) = requests::decide(
            &request.state,
            &request.body,
            asker,
            Command::Withdraw(reason),
            at,
        ) {
            request.state = state;
            save_request(db, &request)?;
            if !threads.contains(&request.thread) {
                threads.push(request.thread);
            }
        }
    }
    Ok(threads)
}

/// The thread's chosen access mode and its project's default for the
/// thread's harness.
pub(in crate::workspace) fn chosen_access(
    db: &Conn,
    thread: ThreadId,
) -> Result<(Option<AccessMode>, Option<AccessMode>), Error> {
    let Some(mut row) = row(
        db,
        "SELECT t.access, p.access FROM threads AS t
        LEFT JOIN project_access AS p ON p.project = t.project AND p.harness = t.harness
        WHERE t.id = ?1",
        [thread.into()],
    )?
    else {
        return Err(Error::NoThread(thread));
    };
    let thread = row.opt_str(0)?.map(|text| from_json(&text)).transpose()?;
    let project = row.opt_str(1)?.map(|text| from_json(&text)).transpose()?;
    Ok((thread, project))
}

/// The thread's access, from the options its harness last reported.
pub(in crate::workspace) fn access(
    db: &Conn,
    thread: ThreadId,
    options: &[viz_protocol::ConfigOption],
) -> Result<Access, Error> {
    let (chosen, project) = chosen_access(db, thread)?;
    Ok(requests::access(options, chosen.as_ref(), project.as_ref()))
}

pub(in crate::workspace) async fn save_thread_access(
    db: &mut dyn Executor,
    thread: ThreadId,
    access: Option<AccessMode>,
) -> Result<(), Error> {
    StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
        .update()
        .access(access.map(Json))
        .exec(db)
        .await?;
    Ok(())
}

pub(in crate::workspace) async fn save_project_access(
    db: &mut dyn Executor,
    project: &str,
    harness: &str,
    access: Option<AccessMode>,
) -> Result<(), Error> {
    if let Some(access) = access {
        StoredProjectAccess::upsert_by_project_and_harness(project, harness)
            .access(Json(access))
            .exec(db)
            .await?;
    } else {
        StoredProjectAccess::delete_by_project_and_harness(db, project, harness).await?;
    }
    Ok(())
}
