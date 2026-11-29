//! Approvals and questions from harnesses, and thread access modes.
//!
//! Every session forwards its requests, tagged with its thread, to one task
//! that holds the workspace. Under the thread's access mode a request is
//! either answered at once or recorded as pending and held until a client or
//! the delegating agent answers it, or until it is withdrawn: by the run
//! stopping, steering or ending, by the harness, or by a restart. A pending
//! request's waiter lives in memory only; the restart withdrawal settles the
//! records left behind.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use tokio::sync::{mpsc, oneshot};
use viz_acp::{ClientEvents, ClientRequest, TerminalAccess};
use viz_protocol::{
    AccessMode, AnswerRequest, AnsweredBy, HarnessRequestId, OptionValue, RequestAnswer,
    RequestBody, RequestState, RunId, RunRequest, RunStatus, SetProjectAccess, ThreadId,
    Withdrawal,
};

use super::{
    Workspace, runs,
    sessions::StoredCatalog,
    sql,
    store::{self, StoredRequest, StoredThread},
};
use crate::{
    error::Error,
    workspace::decisions::{
        lifecycle,
        requests::{self, Admission, Asker, Command},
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
    Answer(RequestAnswer),
    Wait(HarnessRequestId, oneshot::Receiver<RequestAnswer>),
    Refuse,
}

enum Waited {
    Answered(RequestAnswer),
    Dropped,
    HarnessGone,
}

impl Workspace {
    /// The client services a thread's session uses: every request comes to
    /// this workspace, which applies the thread's access mode.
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
                tracing::error!(%thread, %error, "recording a harness request");
                return;
            }
        };
        let (id, answer) = match admitted {
            Admitted::Answer(answer) => {
                let _ = reply.send(answer);
                return;
            }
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
                    tracing::error!(%thread, %error, "withdrawing a harness request");
                }
            }
            Waited::Dropped => {}
        }
    }

    /// Answers at once under full access; otherwise records the request for
    /// the thread's active run. Requests outside a run are refused.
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
            .orm_write(async move |mut db| {
                if !driver.is_current(run)
                    || driver.stopping(run)
                    || runs::status(&mut db, thread, run).await? != Some(RunStatus::Running)
                {
                    return Ok(Admitted::Refuse);
                }
                let binding = StoredThread::require(&mut db, thread)
                    .await?
                    .into_binding()?;
                let (chosen, project) = store::read_chosen_access(&mut db, thread).await?;
                let access =
                    requests::access(&binding.session.options, chosen.as_ref(), project.as_ref());
                if let Admission::Answer(answer) = requests::admit(access.current.kind, &body) {
                    return Ok(Admitted::Answer(answer));
                }
                let watched = updates.is_watched(thread);
                let request = sql::orm_transaction(&mut db, async |tx| {
                    let request = store::insert_request(tx, thread, run, body).await?;
                    StoredThread::require(tx, thread)
                        .await?
                        .touch(tx, |current| lifecycle::on_request(current, watched))
                        .await?;
                    Ok(request)
                })
                .await?;
                let (sender, receiver) = oneshot::channel();
                requests.waiters().insert(
                    request.id,
                    Waiter {
                        run,
                        answer: sender,
                    },
                );
                ws.relist(thread);
                Ok(Admitted::Wait(request.id, receiver))
            })
            .await
    }

    /// Resolves a pending request even if the RPC caller disconnects while
    /// the decision is being saved.
    pub(crate) async fn answer(
        self: &Arc<Self>,
        input: AnswerRequest,
        by: AnsweredBy,
    ) -> Result<RunRequest, Error> {
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move { workspace.apply_answer(input, by).await })
            .await
            .map_err(|error| Error::unavailable(format!("answering request: {error}")))?
    }

    async fn apply_answer(
        self: &Arc<Self>,
        input: AnswerRequest,
        by: AnsweredBy,
    ) -> Result<RunRequest, Error> {
        let AnswerRequest {
            thread,
            request: id,
            answer,
        } = input;
        let requests = Arc::clone(&self.requests);
        let environment = self.environment.clone();
        let ws = Arc::clone(self);
        let (request, delivered) = self
            .db
            .orm_write(async move |mut db| {
                let mut request =
                    StoredRequest::read(&mut db, thread, id)
                        .await?
                        .ok_or_else(|| {
                            Error::not_found(format!("no request {id} in thread {thread}"))
                        })?;
                let binding = StoredThread::require(&mut db, thread)
                    .await?
                    .into_binding()?;
                let asker = Asker {
                    parent: binding
                        .parent
                        .filter(|_| binding.is_local_origin(&environment)),
                };
                request.state = requests::decide(
                    &request.state,
                    &request.body,
                    asker,
                    Command::Answer {
                        by,
                        answer: answer.clone(),
                    },
                    store::now(),
                )?;
                let waiting = requests
                    .waiters()
                    .get(&id)
                    .is_some_and(|waiter| !waiter.answer.is_closed());
                if waiting {
                    StoredRequest::save_state(&mut db, &request).await?;
                }
                let delivered = requests
                    .waiters()
                    .remove(&id)
                    .is_some_and(|waiter| waiting && waiter.answer.send(answer).is_ok());
                if !delivered {
                    request.state = RequestState::Withdrawn {
                        at: store::now(),
                        reason: Withdrawal::Harness,
                    };
                    StoredRequest::save_state(&mut db, &request).await?;
                }
                ws.relist(thread);
                Ok((request, delivered))
            })
            .await?;
        if !delivered {
            return Err(Error::unavailable(
                "the harness no longer waits for this request",
            ));
        }
        Ok(request)
    }

    async fn withdraw_one(
        self: &Arc<Self>,
        thread: ThreadId,
        id: HarnessRequestId,
        reason: Withdrawal,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        self.db
            .orm_write(async move |mut db| {
                let Some(mut request) = StoredRequest::read(&mut db, thread, id).await? else {
                    return Ok(());
                };
                let asker = Asker { parent: None };
                let Ok(state) = requests::decide(
                    &request.state,
                    &request.body,
                    asker,
                    Command::Withdraw(reason),
                    store::now(),
                ) else {
                    return Ok(());
                };
                request.state = state;
                StoredRequest::save_state(&mut db, &request).await?;
                ws.relist(thread);
                Ok(())
            })
            .await
    }

    /// Chooses the thread's access mode, switching the harness's own mode
    /// when the chosen one has one.
    pub(crate) async fn set_thread_access(
        self: &Arc<Self>,
        thread: ThreadId,
        mode: Option<AccessMode>,
    ) -> Result<(), Error> {
        let (mode, target) = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    let options = StoredThread::require(tx, thread)
                        .await?
                        .into_binding()?
                        .session
                        .options;
                    let mode = mode
                        .map(|mode| requests::choose(&options, &mode))
                        .transpose()?;
                    let (_, project) = store::read_chosen_access(tx, thread).await?;
                    let target = mode.clone().or(project);
                    Ok((mode, target))
                })
            })
            .await?;
        if let Some(native) = target.and_then(|target| target.native) {
            self.configure(thread, native.option, OptionValue::Select(native.value))
                .await?;
        }
        self.write_and_publish(
            move |tx| Box::pin(async move { store::save_thread_access(tx, thread, mode).await }),
            move |ws, ()| ws.relist(thread),
        )
        .await
    }

    /// Sets a project's default access mode for one harness. A harness mode
    /// must be one the harness has reported.
    pub(crate) async fn set_project_access(
        self: &Arc<Self>,
        input: SetProjectAccess,
    ) -> Result<(), Error> {
        let SetProjectAccess {
            project,
            harness,
            access,
        } = input;
        let (_, config) = self.harness(Some(&harness))?;
        let config = config.clone();
        let project_for_emit = project.clone();
        self.write_and_publish(
            move |tx| {
                Box::pin(async move {
                    store::StoredProject::require(tx, &project).await?;
                    let access = match access {
                        Some(mode) => {
                            let options = StoredCatalog::load(tx, &harness)
                                .await?
                                .map_or_else(Vec::new, |catalog| catalog.options(&config, None));
                            Some(requests::choose(&options, &mode)?)
                        }
                        None => None,
                    };
                    store::save_project_access(tx, &project, &harness, access).await
                })
            },
            move |ws, ()| ws.project_changed(project_for_emit),
        )
        .await
    }
}
