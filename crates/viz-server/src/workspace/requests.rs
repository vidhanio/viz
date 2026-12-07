//! Questions are recorded by the task that owns the harness session. A
//! committed answer wakes that task, which delivers it from the request row.

use std::{collections::HashMap, future::poll_fn, sync::Arc, task::Poll};

use tokio::sync::oneshot;
use viz_protocol::{
    AnswerRequest, AnsweredBy, AnsweredRequest, HarnessRequestId, RequestAnswer, RequestBody,
    RequestPage, RequestState, RunId, RunStatus, ThreadId, limits,
};

use super::{
    Workspace, runs, state_wire,
    store::{self, StoredThread},
};
use crate::{
    error::Error,
    workspace::decisions::{
        lifecycle,
        requests::{self, Asker, Command},
    },
};

#[derive(Default)]
pub(super) struct Replies(HashMap<HarnessRequestId, oneshot::Sender<RequestAnswer>>);

impl Replies {
    pub(super) fn insert(&mut self, id: HarnessRequestId, reply: oneshot::Sender<RequestAnswer>) {
        self.0.insert(id, reply);
    }

    pub(super) async fn closed(&mut self) -> HarnessRequestId {
        poll_fn(|cx| {
            for (&id, reply) in &mut self.0 {
                if reply.poll_closed(cx).is_ready() {
                    return Poll::Ready(id);
                }
            }
            Poll::Pending
        })
        .await
    }

    pub(super) async fn withdraw(
        &mut self,
        ws: &Workspace,
        thread: ThreadId,
        id: HarnessRequestId,
    ) -> Result<(), Error> {
        self.0.remove(&id);
        ws.db
            .write(async move |tx| store::withdraw_gone(tx, thread, id, true).await)
            .await
    }

    pub(super) async fn deliver(&mut self, ws: &Workspace, thread: ThreadId) -> Result<(), Error> {
        if self.0.is_empty() {
            return Ok(());
        }
        let ids = self.0.keys().copied().collect::<Vec<_>>();
        let states = ws
            .db
            .read(async move |db| {
                let mut states = Vec::with_capacity(ids.len());
                for id in ids {
                    states.push((id, store::request_state(db, thread, id).await?));
                }
                Ok(states)
            })
            .await?;
        for (id, state) in states {
            match state {
                Some(RequestState::Pending) => {}
                Some(RequestState::Answered { answer, .. }) => {
                    let reply = self.0.remove(&id).expect("reply owned by this turn");
                    if reply.send(answer).is_err() {
                        ws.db
                            .write(async move |tx| {
                                store::withdraw_gone(tx, thread, id, false).await
                            })
                            .await?;
                    }
                }
                Some(RequestState::Withdrawn { .. }) | None => {
                    self.0.remove(&id);
                }
            }
        }
        Ok(())
    }

    pub(super) fn into_ids(self) -> Vec<HarnessRequestId> {
        self.0.into_keys().collect()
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
                let request = store::insert_request(tx, thread, run, body).await?;
                store::touch(tx, thread, |current| {
                    lifecycle::on_request(current, watched)
                })
                .await?;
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
            .read(async move |db| store::pending_requests_after(db, thread, after, limit).await)
            .await?;
        let (requests, next) = state_wire::request_page(requests, limit, limits::PAGE_WIRE_BYTES);
        Ok(RequestPage { requests, next })
    }

    /// Reads a request's serialized body, bounded to `limit` bytes.
    pub(crate) async fn read_request_body(
        &self,
        thread: ThreadId,
        id: HarnessRequestId,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, Error> {
        self.db
            .read(async move |db| store::read_request_body(db, thread, id, limit).await)
            .await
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
                let mut request = store::read_request(tx, thread, id).await?.ok_or_else(|| {
                    Error::not_found(format!("no request {id} in thread {thread}"))
                })?;
                let binding = StoredThread::require(tx, thread).await?.into_binding();
                let asker = Asker {
                    parent: binding
                        .parent
                        .filter(|_| binding.parent_environment == from),
                };
                request.state = requests::decide(
                    &request.state,
                    request
                        .body
                        .inline()
                        .expect("a request read from storage is inline"),
                    asker,
                    Command::Answer { by, answer },
                    store::now(),
                )?;
                store::save_request_state(tx, &request).await?;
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
