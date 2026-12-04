//! Delegation: launching each task's child thread and delivering its outcome.
//!
//! A task's record lives with the thread that delegated it (see
//! `workspace::tasks`). The supervisor here drives every task whose parent is
//! still owed its outcome, through the same requests a client makes, whether
//! the child runs on this environment or on a peer:
//!
//! 1. Launch the child with `thread.launch`, or `thread.send` to an earlier
//!    child, keyed by the task's id, so a launch repeated after a crash or a
//!    lost reply finds the same child.
//! 2. Wait with `thread.wait` until the child is idle: no run open and nothing
//!    it delegated still owed. A child that delegates in turn therefore reports
//!    once its own tasks are done and it has acted on their results.
//! 3. Record the child's last run as the task's outcome, and deliver it.
//!
//! A cancelled task's child is told to stop with `thread.stop`, which stops
//! everything it delegated too. Every step repeats safely, so a task picks up
//! after a restart or a partition at whichever step it reached.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{sync::watch, task::JoinHandle, time};
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    AnswerRequest, AnswerTask, AnsweredBy, CancelTask, DelegateTask, IdempotencyKey, LaunchThread,
    ListTasks, Prompt, PromptAttachment, ReadTaskQuestion, ReadThreadState, RequestState,
    RunRequest, RunState, SendInput, StopScope, StopThread, Task, TaskId, TaskList, TaskQuestion,
    TaskStatus, ThreadId, WaitResult, WaitThread,
};

use crate::{
    environments::{LinkState, Peers},
    error::Error,
    rpc::{CallCtx, Principal},
    workspace::{Delegation, Outcome, StoredTask, Workspace, decisions::titles},
};

/// How often owed tasks are looked over without being woken.
const SCAN: Duration = Duration::from_secs(30);
/// How long one wait for a child lasts before it is repeated.
const WAIT: Duration = Duration::from_secs(25);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

pub(crate) struct Tasks {
    workspace: Arc<Workspace>,
    peers: Arc<Peers>,
    shutdown: CancellationToken,
    /// Tasks with a driver running.
    driving: Mutex<HashSet<TaskId>>,
    /// Wakes drivers waiting on a child, so a cancelled task stops its child
    /// now instead of after the current wait.
    cancelled: watch::Sender<()>,
}

impl std::fmt::Debug for Tasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tasks").finish_non_exhaustive()
    }
}

impl Tasks {
    pub(crate) fn new(workspace: Arc<Workspace>, peers: Arc<Peers>) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            peers,
            shutdown: CancellationToken::new(),
            driving: Mutex::default(),
            cancelled: watch::Sender::new(()),
        })
    }

    pub(crate) fn resume(self: &Arc<Self>) -> JoinHandle<()> {
        for (environment, link) in self.peers.links() {
            tokio::spawn(Arc::clone(self).follow_link(environment.to_owned(), link));
        }
        tokio::spawn(Arc::clone(self).supervise())
    }

    /// Republishes an environment's tasks whenever its link comes up or goes
    /// down, so the `reachable` clients gate links on is current rather than
    /// sampled at the task's last change.
    async fn follow_link(
        self: Arc<Self>,
        environment: String,
        mut link: watch::Receiver<LinkState>,
    ) {
        let mut reachable = link.borrow_and_update().is_connected();
        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => return,
                changed = link.changed() => if changed.is_err() { return },
            }
            let now = link.borrow_and_update().is_connected();
            if now == reachable {
                continue;
            }
            reachable = now;
            if let Err(error) = self.workspace.link_changed(environment.clone()).await {
                tracing::warn!(%environment, error = &error as &dyn std::error::Error, "republishing tasks after a link change");
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub(crate) fn wire(&self, task: &StoredTask) -> Task {
        task.wire(task.environment == self.peers.local || self.peers.reachable(&task.environment))
    }

    pub(crate) async fn list(&self, parent: Option<ThreadId>) -> Result<Vec<Task>, Error> {
        Ok(self
            .workspace
            .tasks(parent)
            .await?
            .iter()
            .map(|task| self.wire(task))
            .collect())
    }

    /// Delegates a task from `parent`. The first launch happens here, so a
    /// task its environment refuses outright fails this call and is not
    /// recorded; one that cannot reach its environment yet is retried.
    pub(crate) async fn delegate(self: &Arc<Self>, input: DelegateTask) -> Result<Task, Error> {
        let parent = input.parent;
        let environment = input
            .environment
            .unwrap_or_else(|| self.peers.local.clone());
        if environment != self.peers.local && self.peers.get(&environment).is_none() {
            return Err(Error::invalid(format!("unknown environment {environment}")));
        }
        if input.text.trim().is_empty() {
            return Err(Error::invalid("a task needs text"));
        }
        let title = match input.title.as_deref().map(str::trim) {
            Some(title) if (1..=200).contains(&title.chars().count()) => title.to_owned(),
            Some(_) => return Err(Error::invalid("a task title must have 1 to 200 characters")),
            None => titles::from_prompt(&input.text),
        };
        let delegation = Delegation {
            text: input.text,
            placement: input.placement,
            thread: input.thread,
            attachments: input.attachments,
        };
        let request_id = input.request_id.map(|key| key.as_str().to_owned());
        let (task, created) = self
            .workspace
            .record_task(parent, environment, request_id, title, delegation)
            .await?;
        if !created || !self.claim(task.id) {
            return Ok(self.wire(&task));
        }
        let id = task.id;
        match self.launch(&task).await {
            Ok(child) => self.workspace.task_launched(id, child).await?,
            Err(error) if error.rejected() => {
                self.release(id);
                self.workspace.forget_task(id).await?;
                return Err(error);
            }
            Err(error) => {
                tracing::info!(task = %id, error = &error as &dyn std::error::Error, "launching a task later");
            }
        }
        self.spawn_driver(id);
        let task = self.workspace.task(id).await?.ok_or(Error::NoTask(id))?;
        Ok(self.wire(&task))
    }

    /// Cancels a task; `parent`, when given, must have delegated it.
    pub(crate) async fn cancel(
        self: &Arc<Self>,
        id: TaskId,
        parent: Option<ThreadId>,
    ) -> Result<Task, Error> {
        let task = self.workspace.stop_task(id, parent).await?;
        self.cancelled.send_replace(());
        Ok(self.wire(&task))
    }

    async fn supervise(self: Arc<Self>) {
        loop {
            match self.workspace.owed_tasks().await {
                Ok(tasks) => {
                    for task in tasks {
                        if self.claim(task.id) {
                            self.spawn_driver(task.id);
                        }
                    }
                }
                Err(error) => tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "reading delegated tasks"
                ),
            }
            tokio::select! {
                () = self.shutdown.cancelled() => return,
                () = self.workspace.tasks.notified() => {},
                () = time::sleep(SCAN) => {},
            }
        }
    }

    /// Marks `id` as driven, returning whether it was not already.
    fn claim(&self, id: TaskId) -> bool {
        self.driving.lock().expect("tasks lock poisoned").insert(id)
    }

    fn release(&self, id: TaskId) {
        self.driving
            .lock()
            .expect("tasks lock poisoned")
            .remove(&id);
    }

    fn spawn_driver(self: &Arc<Self>, id: TaskId) {
        let tasks = Arc::clone(self);
        tokio::spawn(async move {
            tasks.drive(id).await;
            tasks.release(id);
        });
    }

    /// Steps a task until its parent has its outcome, retrying failed steps
    /// with backoff.
    async fn drive(&self, id: TaskId) {
        let mut retry = RETRY_MIN;
        loop {
            let step = tokio::select! {
                () = self.shutdown.cancelled() => return,
                step = self.step(id) => step,
            };
            match step {
                Ok(true) => return,
                Ok(false) => retry = RETRY_MIN,
                Err(error) => {
                    tracing::debug!(task = %id, error = &error as &dyn std::error::Error, "retrying a delegated task");
                    tokio::select! {
                        () = self.shutdown.cancelled() => return,
                        () = time::sleep(retry) => {},
                    }
                    retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
    }

    /// Takes the task's next step, returning whether it is done.
    async fn step(&self, id: TaskId) -> Result<bool, Error> {
        // Subscribed before the read, so a cancel after it still interrupts
        // the wait below.
        let mut cancelled = self.cancelled.subscribe();
        let Some(task) = self.workspace.task(id).await? else {
            return Ok(true);
        };
        if task.status.is_settled() {
            return Ok(true);
        }
        if task.environment != self.peers.local && self.peers.get(&task.environment).is_none() {
            let outcome = if task.stop {
                Outcome::of(TaskStatus::Cancelled)
            } else {
                Outcome::failed(format!(
                    "environment {} is no longer configured",
                    task.environment
                ))
            };
            self.settle(id, outcome).await?;
            return Ok(false);
        }
        let Some(child) = task.thread else {
            if task.stop {
                self.settle(id, Outcome::of(TaskStatus::Cancelled)).await?;
                return Ok(false);
            }
            match self.launch(&task).await {
                Ok(child) => self.workspace.task_launched(id, child).await?,
                Err(error) if error.rejected() => {
                    self.settle(id, Outcome::failed(viz_rpc::report(&error)))
                        .await?;
                }
                Err(error) => return Err(error),
            }
            return Ok(false);
        };
        // A stop is re-sent on every step until the child is seen to end, so
        // it survives a partition and a restart.
        if task.stop {
            self.stop_child(&task.environment, child).await?;
        }
        let waited = tokio::select! {
            waited = self.wait(&task.environment, child) => waited,
            _ = cancelled.changed(), if !task.stop => return Ok(false),
        };
        match waited {
            Ok(waited) if waited.timed_out => {}
            Ok(waited) => {
                let outcome = Outcome::from_run(task.stop, waited.run.map(|run| run.state));
                self.settle(id, outcome).await?;
            }
            Err(error) if error.rejected() => {
                self.settle(
                    id,
                    Outcome::failed(format!(
                        "its child thread is gone: {}",
                        viz_rpc::report(&error)
                    )),
                )
                .await?;
            }
            Err(error) => return Err(error),
        }
        Ok(false)
    }

    async fn settle(&self, id: TaskId, outcome: Outcome) -> Result<(), Error> {
        self.workspace.task_settled(id, outcome).await
    }

    /// Launches the task's child, or gives the task to its earlier child.
    async fn launch(&self, task: &StoredTask) -> Result<ThreadId, Error> {
        let input = task
            .input
            .clone()
            .ok_or_else(|| Error::corrupt("an unlaunched task lost its request"))?;
        let local = task.environment == self.peers.local;
        let mut prompt = Prompt::new(input.text);
        for info in self
            .workspace
            .attachment_infos(task.parent, input.attachments)
            .await?
        {
            if !local {
                let bytes = self
                    .workspace
                    .read_blob(info.reference.blob.as_str(), info.size)
                    .await?;
                self.peers
                    .push_blob(&task.environment, info.reference.blob.as_str(), bytes)
                    .await?;
            }
            prompt.append_attachment(PromptAttachment {
                id: info.reference.blob.to_string(),
                name: info.reference.name,
                mime: info.reference.mime,
            });
        }
        let key = IdempotencyKey::try_from(task.id.to_string())
            .map_err(|error| Error::corrupt(error.to_string()))?;
        if let Some(child) = input.thread {
            let send = SendInput {
                thread: child,
                prompt: Some(prompt),
                request_id: Some(key),
            };
            if local {
                self.workspace.require_child(task.parent, child).await?;
                self.workspace.send(Principal::Local, send).await?;
            } else {
                self.peers
                    .call(&task.environment, &send, Duration::ZERO)
                    .await?;
            }
            return Ok(child);
        }
        let launch = LaunchThread {
            title: Some(task.title.clone()),
            prompt: Some(prompt),
            request_id: Some(key),
            placement: input.placement,
            options: std::collections::BTreeMap::new(),
            parent: Some(task.parent),
        };
        let launched = if local {
            self.workspace
                .launch(CallCtx::operator(Principal::Local), launch)
                .await?
        } else {
            self.peers
                .call(&task.environment, &launch, Duration::ZERO)
                .await?
        };
        Ok(launched.thread)
    }

    async fn wait(&self, environment: &str, thread: ThreadId) -> Result<WaitResult, Error> {
        if environment == self.peers.local {
            self.workspace.wait_run(thread, None, WAIT).await
        } else {
            let wait = WaitThread {
                thread,
                run: None,
                timeout_ms: Some(u64::try_from(WAIT.as_millis()).unwrap_or(u64::MAX)),
            };
            self.peers.call(environment, &wait, WAIT).await
        }
    }

    /// The task's child thread and where it runs.
    async fn child(&self, id: TaskId) -> Result<(StoredTask, ThreadId), Error> {
        let task = self.workspace.task(id).await?.ok_or(Error::NoTask(id))?;
        let thread = task
            .thread
            .ok_or_else(|| Error::invalid(format!("task {id} has not started its thread yet")))?;
        Ok((task, thread))
    }

    /// The question the task's child is waiting on, read from wherever it
    /// runs.
    pub(crate) async fn question(&self, id: TaskId) -> Result<Option<RunRequest>, Error> {
        let (task, thread) = self.child(id).await?;
        let state = if task.environment == self.peers.local {
            self.workspace.state(thread).await?
        } else {
            self.peers
                .call(
                    &task.environment,
                    &ReadThreadState { thread },
                    Duration::ZERO,
                )
                .await?
                .state
        };
        Ok(state
            .requests
            .into_iter()
            .find(|request| matches!(request.state, RequestState::Pending)))
    }

    /// Answers the task's child as the thread that delegated it.
    pub(crate) async fn answer(&self, input: AnswerTask) -> Result<RunRequest, Error> {
        let (task, thread) = self.child(input.task).await?;
        let answer = AnswerRequest {
            thread,
            request: input.request,
            answer: input.answer,
            on_behalf_of: Some(task.parent),
        };
        if task.environment == self.peers.local {
            self.workspace
                .answer(answer, AnsweredBy::Agent(task.parent), None)
                .await
        } else {
            self.peers
                .call(&task.environment, &answer, Duration::ZERO)
                .await
        }
    }

    /// Tells a cancelled task's child to stop its turn and drop its queue.
    async fn stop_child(&self, environment: &str, thread: ThreadId) -> Result<(), Error> {
        if environment == self.peers.local {
            return self.workspace.stop(thread, StopScope::All).await;
        }
        let stop = StopThread {
            thread,
            scope: StopScope::All,
        };
        match self.peers.call(environment, &stop, Duration::ZERO).await {
            // The child is gone; the wait reports how it ended.
            Err(error) if error.rejected() => Ok(()),
            result => result.map(drop),
        }
    }
}

crate::rpc::handlers! {
    Arc<Tasks> {
        CancelTask, |tasks, CancelTask { task, parent }| { tasks.cancel(task, parent).await }
        DelegateTask, |tasks, input| { tasks.delegate(input).await }
        ListTasks, |tasks, ListTasks { parent }| {
            Ok(TaskList { tasks: tasks.list(parent).await? })
        }
        ReadTaskQuestion, |tasks, ReadTaskQuestion { task }| {
            Ok(TaskQuestion { question: tasks.question(task).await? })
        }
        AnswerTask, |tasks, input| { tasks.answer(input).await }
    }
}

impl Outcome {
    const fn of(status: TaskStatus) -> Self {
        Self {
            status,
            result: None,
            error: None,
        }
    }

    const fn failed(error: String) -> Self {
        Self {
            status: TaskStatus::Failed,
            result: None,
            error: Some(error),
        }
    }

    /// A task's outcome from its idle child's last run. A run a stop ended
    /// counts as cancelled; one that finished first keeps its answer.
    fn from_run(stopped: bool, last: Option<RunState>) -> Self {
        match last {
            Some(RunState::Completed { answer }) => Self {
                status: TaskStatus::Completed,
                result: answer,
                error: None,
            },
            Some(RunState::Cancelled | RunState::Interrupted { .. }) if stopped => {
                Self::of(TaskStatus::Cancelled)
            }
            Some(RunState::Cancelled) => Self::of(TaskStatus::Cancelled),
            Some(RunState::Failed { error } | RunState::Interrupted { error }) => {
                Self::failed(error.unwrap_or_else(|| "its child's run failed".to_owned()))
            }
            Some(RunState::Queued | RunState::Running) | None => {
                Self::failed("its child ran nothing".to_owned())
            }
        }
    }
}
