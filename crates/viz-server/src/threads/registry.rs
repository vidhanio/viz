//! Thread actor registry: lazily spawns and addresses per-thread actors.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
};

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::ProcessTracker;
use viz_protocol::{
    Event, QuestionAnswer, RequestId, SendOutcome, ThreadDetail, ThreadId, ThreadStatus, Timer,
    TurnId, TurnSummary, WaitOutcome,
};

use super::{
    Actor, ChildFinished, EVENT_CAPACITY, PendingTurnIds, Reply, SpawnAdmission, Subscription,
    ThreadResult, ThreadsConfig, ThreadsError, UpdateAdmission, Waiters, events::ThreadBus,
    idle::IdleBudget,
};
use crate::store::{NewTurn, Store, StoreError, StoredThread, ThreadPatch};

type StoreResult<T> = Result<T, StoreError>;

pub(super) enum RegistryMessage {
    Handle {
        thread_id: ThreadId,
        reply: oneshot::Sender<StoreResult<mpsc::Sender<Command>>>,
    },
    Remove(ThreadId),
    Statuses {
        reply: oneshot::Sender<BTreeMap<ThreadId, ThreadStatus>>,
    },
}

pub(super) enum Command {
    Send {
        turn: NewTurn,
        reply: Reply<SendOutcome>,
    },
    WaitTurn {
        turn_id: TurnId,
        reply: Reply<WaitOutcome>,
    },
    ReserveSpawn {
        key: String,
        reply: Reply<SpawnAdmission>,
    },
    ChildFinished {
        result: ChildFinished,
        reply: Reply<bool>,
    },
    Stop(Reply<()>),
    Answer {
        request_id: RequestId,
        answer: QuestionAnswer,
        reply: Reply<()>,
    },
    FireTimer {
        timer: Timer,
        next_due_at: Option<i64>,
        reply: Reply<Option<TurnSummary>>,
    },
    Wait(Reply<WaitOutcome>),
    Observe(Reply<Subscription>),
    Detail(Reply<ThreadDetail>),
    Drain {
        reply: Reply<()>,
    },
    Update {
        patch: ThreadPatch,
        admission: Option<UpdateAdmission>,
        reply: Reply<StoredThread>,
    },
    Move {
        cwd: String,
        repo: String,
        reply: Reply<StoredThread>,
    },
    Delete(Reply<bool>),
}

pub(super) struct ActorHandle {
    commands: mpsc::Sender<Command>,
    status: watch::Receiver<ThreadStatus>,
}

pub(super) struct Registry {
    pub(super) store: Store,
    pub(super) settings: Arc<ThreadsConfig>,
    pub(super) bus: ThreadBus,
    pub(super) pending_turn_ids: PendingTurnIds,
    pub(super) workspace: broadcast::Sender<Event>,
    pub(super) actors: HashMap<ThreadId, ActorHandle>,
    pub(super) idle_budget: Arc<IdleBudget>,
    pub(super) processes: ProcessTracker,
    pub(super) cancel: CancellationToken,
    pub(super) tasks: TaskTracker,
}

impl Registry {
    pub(super) fn spawn(self, requests: mpsc::Receiver<RegistryMessage>) {
        let tasks = self.tasks.clone();
        tasks.spawn(self.run(requests));
    }

    async fn run(mut self, mut requests: mpsc::Receiver<RegistryMessage>) {
        loop {
            tokio::select! {
                () = self.cancel.cancelled() => break,
                message = requests.recv() => {
                    let Some(message) = message else { break };
                    match message {
                        RegistryMessage::Handle { thread_id, reply } => {
                            deliver_registry(reply, self.handle(thread_id).await);
                        }
                        RegistryMessage::Remove(thread_id) => {
                            self.actors.remove(&thread_id);
                        }
                        RegistryMessage::Statuses { reply } => {
                            let statuses = self
                                .actors
                                .iter()
                                .map(|(thread_id, actor)| {
                                    (thread_id.clone(), *actor.status.borrow())
                                })
                                .collect();
                            if reply.send(statuses).is_err() {
                                tracing::trace!("status requester went away");
                            }
                        }
                    }
                }
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "actor creation wires storage, catalog, bus, cancellation, and task tracking in one place"
    )]
    async fn handle(&mut self, thread_id: ThreadId) -> StoreResult<mpsc::Sender<Command>> {
        let stale_actor = match self.actors.get(&thread_id) {
            Some(actor) if !actor.commands.is_closed() => return Ok(actor.commands.clone()),
            Some(_) => {
                self.actors.remove(&thread_id);
                true
            }
            None => false,
        };
        if stale_actor {
            let _interrupted = self.store.interrupt_running_turn(thread_id.clone()).await?;
        }
        let Some(stored) = self.store.get_thread(thread_id.clone()).await? else {
            return Err(StoreError::NoThread(thread_id));
        };
        let (commands, command_rx) = mpsc::channel(super::COMMAND_CAPACITY);
        let (eviction_tx, evictions) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (status_tx, status_rx) = watch::channel(stored.summary.status);
        let actor = Actor {
            thread_id: thread_id.clone(),
            store: self.store.clone(),
            settings: Arc::clone(&self.settings),
            child: stored.summary.parent.is_some(),
            bot: stored.summary.bot.is_some(),
            archived: stored.summary.archived,
            workspace: self.workspace.clone(),
            commands: command_rx,
            eviction_tx,
            evictions,
            idle_budget: Arc::clone(&self.idle_budget),
            processes: self.processes.clone(),
            events,
            revision: 0,
            summary_changed: false,
            execution: super::execution::Execution::Cold,
            waiters: Waiters::default(),
            pending_turn_ids: self.pending_turn_ids.clone(),
            settle_barrier: None,
            pending_child: None,
            discarded_turns: VecDeque::new(),
            reserved_spawns: BTreeMap::new(),
            idle_deadline: None,
            last_turn: (stored.summary.status == ThreadStatus::Error)
                .then_some(viz_protocol::TurnOutcome::Failed),
            status: stored.summary.status,
            status_tx,
            session_id: stored.session_id,
            options: Vec::new(),
            slash_commands: Vec::new(),
            cancel: self.cancel.clone(),
            bus: self.bus.clone(),
            exited: false,
            exit_reason: None,
        };
        self.tasks.clone().spawn(actor.run());
        self.actors.insert(
            thread_id,
            ActorHandle {
                commands: commands.clone(),
                status: status_rx,
            },
        );
        Ok(commands)
    }
}

pub(super) async fn registry_handle(
    registry: &mpsc::Sender<RegistryMessage>,
    thread_id: ThreadId,
) -> ThreadResult<mpsc::Sender<Command>> {
    let (reply, response) = oneshot::channel();
    registry
        .send(RegistryMessage::Handle { thread_id, reply })
        .await
        .map_err(|_closed| ThreadsError::Closed)?;
    response
        .await
        .map_err(|_closed| ThreadsError::Closed)?
        .map_err(ThreadsError::from)
}

pub(super) async fn registry_command<R>(
    registry: &mpsc::Sender<RegistryMessage>,
    thread_id: ThreadId,
    make: impl FnOnce(Reply<R>) -> Command,
) -> ThreadResult<R> {
    let commands = registry_handle(registry, thread_id).await?;
    let (reply, response) = oneshot::channel();
    commands
        .send(make(reply))
        .await
        .map_err(|_closed| ThreadsError::Closed)?;
    response.await.map_err(|_closed| ThreadsError::Closed)?
}

fn deliver_registry<T>(sender: oneshot::Sender<T>, value: T) {
    if sender.send(value).is_err() {
        tracing::trace!("registry requester went away");
    }
}
