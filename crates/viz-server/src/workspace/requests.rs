//! Questions from harnesses during a run.
//!
//! Every session forwards its elicitation requests, tagged with its thread, to
//! one task that holds the workspace. Each request is recorded as pending and
//! held until a client or the delegating agent answers it, or until it is
//! withdrawn: by the run stopping, steering or ending, by the harness, or by a
//! restart. A pending request's waiter lives in memory only; the restart
//! withdrawal settles the records left behind.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use tokio::sync::{mpsc, oneshot};
use viz_acp::{ClientEvents, ClientRequest, TerminalAccess};
use viz_protocol::{
    AnswerRequest, AnsweredBy, AnsweredRequest, HarnessRequestId, RequestAnswer, RequestBody,
    RequestPage, RequestState, RunId, RunStatus, ThreadId, Withdrawal, limits,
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
pub(super) struct Requests {
    waiters: Mutex<HashMap<HarnessRequestId, Waiter>>,
}

struct Waiter {
    run: RunId,
    answer: oneshot::Sender<RequestAnswer>,
}

impl Requests {
    fn waiters(&self) -> std::sync::MutexGuard<'_, HashMap<HarnessRequestId, Waiter>> {
        self.waiters.lock().expect("workspace lock poisoned")
    }

    /// Lets go of a run's waiters: the harness sees each request cancelled.
    pub(super) fn release_run(&self, run: RunId) {
        self.waiters().retain(|_, waiter| waiter.run != run);
    }
}

enum Admitted {
    Wait(HarnessRequestId, oneshot::Receiver<RequestAnswer>),
    Refuse,
}

enum Waited {
    Answered(RequestAnswer),
    Dropped,
    HarnessGone,
}

impl Workspace {
    /// The client services a thread's session uses: every elicitation request
    /// comes to this workspace.
    pub(super) fn client_events(self: &Arc<Self>, thread: ThreadId) -> ClientEvents {
        let (sender, mut receiver) = mpsc::channel(32);
        let workspace = Arc::downgrade(self);
        let closing = self.closing.clone();
        self.jobs.spawn(async move {
            let mut requests = FuturesUnordered::new();
            loop {
                tokio::select! {
                    () = closing.cancelled() => break,
                    Some(()) = requests.next(), if !requests.is_empty() => {},
                    request = receiver.recv(), if requests.len() < 32 => {
                        let (Some(request), Some(workspace)) = (request, workspace.upgrade()) else {
                            break;
                        };
                        requests.push(async move { workspace.serve(thread, request).await });
                    }
                }
            }
            while requests.next().await.is_some() {}
        });
        ClientEvents {
            requests: Some(sender),
            terminals: TerminalAccess::Local,
        }
    }

    async fn serve(self: &Arc<Self>, thread: ThreadId, request: ClientRequest) {
        let ClientRequest { body, mut reply } = request;
        let admitted = match self.admit(thread, body).await {
            Ok(admitted) => admitted,
            Err(error) => {
                tracing::error!(%thread, error = &error as &dyn std::error::Error, "recording a harness request");
                return;
            }
        };
        let (id, answer) = match admitted {
            Admitted::Refuse => return,
            Admitted::Wait(id, answer) => (id, answer),
        };
        let waited = tokio::select! {
            answer = answer => answer.map_or(Waited::Dropped, Waited::Answered),
            () = reply.closed() => Waited::HarnessGone,
            () = self.closing.cancelled() => Waited::Dropped,
        };
        match waited {
            Waited::Answered(answer) => {
                let _ = reply.send(answer);
            }
            Waited::HarnessGone => {
                self.requests.waiters().remove(&id);
                if let Err(error) = self.withdraw_one(thread, id, Withdrawal::Harness).await {
                    tracing::error!(%thread, error = &error as &dyn std::error::Error, "withdrawing a harness request");
                }
            }
            Waited::Dropped => {}
        }
    }

    /// Records the request for the thread's active run. Requests outside a run
    /// are refused.
    async fn admit(
        self: &Arc<Self>,
        thread: ThreadId,
        body: RequestBody,
    ) -> Result<Admitted, Error> {
        let Some(driver) = self.workers.get(thread) else {
            return Ok(Admitted::Refuse);
        };
        let Some(run) = driver.active_run() else {
            return Ok(Admitted::Refuse);
        };
        let updates = Arc::clone(&self.updates);
        let requests = Arc::clone(&self.requests);
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                if !driver.is_current(run)
                    || driver.stopping(run)
                    || runs::status(tx, thread, run)? != Some(RunStatus::Running)
                    || runs::stop_requested(tx, run)?
                {
                    return Ok(Admitted::Refuse);
                }
                let watched = updates.is_watched(thread);
                let request = store::insert_request(tx, thread, run, body)?;
                store::touch(tx, thread, |current| {
                    lifecycle::on_request(current, watched)
                })?;
                // Waiting starts with the commit: an answer can only find the
                // request once it is stored.
                let (sender, receiver) = oneshot::channel();
                let id = request.id;
                tx.after(move || {
                    requests.waiters().insert(
                        id,
                        Waiter {
                            run,
                            answer: sender,
                        },
                    );
                    ws.relist(thread);
                });
                Ok(Admitted::Wait(id, receiver))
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
            .read(move |db| store::pending_requests_after(db, thread, after, limit))
            .await?;
        let (requests, next) = state_wire::request_page(requests, limit, limits::PAGE_WIRE_BYTES);
        Ok(RequestPage { requests, next })
    }

    /// Reads one byte range of a request's serialized body.
    pub(crate) async fn read_request_chunk_optional(
        &self,
        thread: ThreadId,
        id: HarnessRequestId,
        offset: u64,
        len: usize,
    ) -> Result<Option<(Vec<u8>, u64)>, Error> {
        self.db
            .read(move |db| store::read_request_body(db, thread, id, offset, len))
            .await
    }

    /// Test seam for the admission race: a durable stop is enough to refuse
    /// a question even when the driver has not observed its signal yet.
    #[cfg(test)]
    pub(super) async fn admits_for_test(
        self: &Arc<Self>,
        thread: ThreadId,
        body: RequestBody,
    ) -> bool {
        matches!(self.admit(thread, body).await, Ok(Admitted::Wait(..)))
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
        let requests = Arc::clone(&self.requests);
        let ws = Arc::clone(self);
        let (delivery, delivered) = oneshot::channel();
        let mut request = self
            .db
            .write(move |tx| {
                let mut request = store::read_request(tx, thread, id)?.ok_or_else(|| {
                    Error::not_found(format!("no request {id} in thread {thread}"))
                })?;
                let binding = StoredThread::require(tx, thread)?.into_binding();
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
                    Command::Answer {
                        by,
                        answer: answer.clone(),
                    },
                    store::now(),
                )?;
                store::save_request_state(tx, &request)?;
                // Do not consume the waiter or let the harness act until the
                // answer commits. A failed commit leaves the question
                // answerable.
                tx.after(move || {
                    let waiting = requests.waiters().remove(&id);
                    let accepted = waiting.is_some_and(|waiter| waiter.answer.send(answer).is_ok());
                    let _ = delivery.send(accepted);
                    ws.relist(thread);
                });
                Ok(request)
            })
            .await?;
        if !delivered
            .await
            .expect("the committed answer runs its delivery hook")
        {
            request.state = RequestState::Withdrawn {
                at: store::now(),
                reason: Withdrawal::Harness,
            };
            let ws = Arc::clone(self);
            self.db
                .write(move |tx| {
                    store::save_request_state(tx, &request)?;
                    tx.after(move || ws.relist(thread));
                    Ok(())
                })
                .await?;
            return Err(Error::unavailable(
                "the harness no longer waits for this request",
            ));
        }
        Ok(AnsweredRequest {
            thread,
            request: request.id,
            run: request.run,
            state: request.state,
        })
    }

    async fn withdraw_one(
        self: &Arc<Self>,
        thread: ThreadId,
        id: HarnessRequestId,
        reason: Withdrawal,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                let Some(mut request) = store::read_request(tx, thread, id)? else {
                    return Ok(());
                };
                let asker = Asker { parent: None };
                let Ok(state) = requests::decide(
                    &request.state,
                    request
                        .body
                        .inline()
                        .expect("a request read from storage is inline"),
                    asker,
                    Command::Withdraw(reason),
                    store::now(),
                ) else {
                    return Ok(());
                };
                request.state = state;
                store::save_request_state(tx, &request)?;
                tx.after(move || ws.relist(thread));
                Ok(())
            })
            .await
    }
}
