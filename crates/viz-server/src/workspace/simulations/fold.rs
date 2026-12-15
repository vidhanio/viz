//! Incremental projection agrees with a fresh baseline.
//!
//! Generated row writes run through the real writer, so change capture,
//! foreign-key cascades and the writer's projection all take part. A replica
//! folds every published record. After each step it must equal a baseline read
//! from scratch, including after a write rolls back, after the subscriber
//! starts again from a new baseline, and after the server restarts. The
//! replica and baseline here also serve the state-machine simulation, which
//! drives a live harness.

use std::collections::BTreeMap;

use proptest::prelude::*;
use tokio::sync::broadcast::error::TryRecvError;
use viz_protocol::{
    ChildThread, ConfigOption, DraftId, DraftSummary, FieldKind, FormValue, OptionChoice,
    OptionControl, Project, Prompt, PromptRef, QuestionField, RequestAnswer, RequestBody,
    SlashCommand, ThreadChange, ThreadId, ThreadState, ThreadSummary, WorkspaceChange,
};

use super::Sim;
use crate::{
    error::Error,
    workspace::{
        Outcome as DelegationOutcome, StoredId as _,
        broadcast::{Change, Record, RecordChange},
        columns::{ObservedSession, StoredPrompt},
        db::Tx,
        requests::StoredOutcome as RequestStoredOutcome,
    },
};

/// The project paths a case chooses among.
const PROJECTS: [&str; 3] = ["/sim/a", "/sim/b", "/sim/c"];

/// One generated step.
#[derive(Debug, Clone)]
enum Step {
    Commit(Write),
    /// The write, then a failure: nothing it did may publish.
    RolledBack(Write),
    /// The subscriber starts again from a new baseline.
    Resubscribe,
    Restart,
}

/// One generated write. A `u8` picks among the threads created so far,
/// deleted or not.
#[derive(Debug, Clone)]
enum Write {
    AddProject(usize),
    RemoveProject(usize),
    /// Creates the newest thread the case knows, in an optional project.
    NewThread(Option<usize>),
    /// Points a thread at a worktree, or at none.
    Worktree(u8, Option<usize>),
    /// Adds a select option with one choice: WITHOUT ROWID children.
    AddOption(u8),
    ClearOptions(u8),
    AddCommand(u8),
    /// Queues a configure run with one option change.
    Configure(u8),
    Queue(u8),
    CancelQueued(u8),
    /// Opens a question with one field on the thread's latest run.
    Ask(u8),
    /// Answers the thread's pending questions with a value per field.
    Answer(u8),
    Draft(u8, String),
    DeleteDraft(u8),
    Delegate(u8, u8),
    FinishDelegations(u8),
    DeleteThread(u8),
}

fn step() -> impl Strategy<Value = Step> {
    let project = 0..PROJECTS.len();
    let write = prop_oneof![
        project.clone().prop_map(Write::AddProject),
        project.clone().prop_map(Write::RemoveProject),
        proptest::option::of(project.clone()).prop_map(Write::NewThread),
        (any::<u8>(), proptest::option::of(project))
            .prop_map(|(thread, path)| Write::Worktree(thread, path)),
        any::<u8>().prop_map(Write::AddOption),
        any::<u8>().prop_map(Write::ClearOptions),
        any::<u8>().prop_map(Write::AddCommand),
        any::<u8>().prop_map(Write::Configure),
        any::<u8>().prop_map(Write::Queue),
        any::<u8>().prop_map(Write::CancelQueued),
        any::<u8>().prop_map(Write::Ask),
        any::<u8>().prop_map(Write::Answer),
        (any::<u8>(), "[a-z]{0,8}").prop_map(|(thread, text)| Write::Draft(thread, text)),
        any::<u8>().prop_map(Write::DeleteDraft),
        (any::<u8>(), any::<u8>()).prop_map(|(parent, child)| Write::Delegate(parent, child)),
        any::<u8>().prop_map(Write::FinishDelegations),
        any::<u8>().prop_map(Write::DeleteThread),
    ];
    prop_oneof![
        8 => write.clone().prop_map(Step::Commit),
        2 => write.prop_map(Step::RolledBack),
        1 => Just(Step::Resubscribe),
        1 => Just(Step::Restart),
    ]
}

/// What a client folds from the published records: the directory and each
/// thread's state. Transcript entries, live previews and notices are outside
/// it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Replica {
    projects: BTreeMap<String, Project>,
    threads: BTreeMap<ThreadId, ThreadSummary>,
    children: BTreeMap<ThreadId, ChildThread>,
    drafts: BTreeMap<DraftId, DraftSummary>,
    states: BTreeMap<ThreadId, ThreadState>,
}

impl Replica {
    fn apply(&mut self, change: WorkspaceChange) {
        match change {
            WorkspaceChange::ProjectUpsert { project } => {
                self.projects.insert(project.path.clone(), *project);
            }
            WorkspaceChange::ProjectRemoved { project } => {
                self.projects.remove(&project);
            }
            WorkspaceChange::ThreadUpsert { thread } => {
                self.threads.insert(thread.id, *thread);
            }
            WorkspaceChange::ThreadRemoved { thread } => {
                self.threads.remove(&thread);
            }
            WorkspaceChange::ChildUpsert { child } => {
                self.children.insert(child.id, *child);
            }
            WorkspaceChange::ChildRemoved { thread } => {
                self.children.remove(&thread);
            }
            WorkspaceChange::DraftSummaryUpsert { draft } => {
                self.drafts.insert(draft.id, *draft);
            }
            WorkspaceChange::DraftRemoved { draft } => {
                self.drafts.remove(&draft);
            }
            WorkspaceChange::Resync => panic!("a commit published a resync"),
        }
    }

    /// Applies `record`.
    fn fold(&mut self, record: &Record) {
        match &record.change {
            RecordChange::Directory(change) => self.apply(decoded(change)),
            RecordChange::Thread(change) => {
                let thread = record.thread.expect("a thread record names its thread");
                match decoded(change) {
                    ThreadChange::State(state) => {
                        self.states.insert(thread, *state);
                    }
                    ThreadChange::Reset => {
                        self.states.remove(&thread);
                    }
                    ThreadChange::Upsert(_) | ThreadChange::Live(_) | ThreadChange::Notice(_) => {}
                }
            }
        }
    }
}

pub(super) fn decoded<T: serde::de::DeserializeOwned>(encoded: &viz_protocol::Encoded<T>) -> T {
    let bytes = viz_protocol::encode(encoded).expect("an encoded record");
    viz_protocol::decode(&bytes).expect("a decodable record")
}

/// A subscriber: its replica, the revision it reflects, and the receiver it
/// folds from.
pub(super) struct Subscriber {
    pub(super) replica: Replica,
    seq: u64,
    updates: tokio::sync::broadcast::Receiver<Change>,
}

impl Sim {
    /// A fresh baseline of everything the fold covers, read in one writer
    /// turn with the receiver pinned at its revision, so it is consistent
    /// while a live harness keeps writing.
    pub(super) async fn baseline(&self) -> Subscriber {
        let broadcast = std::sync::Arc::clone(&self.ws.broadcast);
        self.ws
            .db
            .write(async move |tx| {
                let updates = broadcast.updates.subscribe();
                let mut replica = Replica::default();
                for change in broadcast.directory(tx).await? {
                    replica.apply(change);
                }
                let threads: Vec<_> = replica.threads.keys().copied().collect();
                for thread in threads {
                    let state = broadcast.state(tx, thread).await?;
                    replica.states.insert(thread, state);
                }
                Ok(Subscriber {
                    replica,
                    seq: tx.revision(),
                    updates,
                })
            })
            .await
            .expect("a baseline")
    }

    /// Runs `write`, then rolls it back unless `commit`. Returns whether it
    /// committed: a generated write may also fail on its own.
    async fn write(&self, write: Write, threads: Vec<ThreadId>, commit: bool) -> bool {
        self.ws
            .db
            .write(async move |tx| {
                write.apply(tx, &threads).await?;
                if commit {
                    Ok(())
                } else {
                    Err(Error::invalid("rolled back"))
                }
            })
            .await
            .is_ok()
    }
}

impl Subscriber {
    fn fold(&mut self, change: &Change) {
        let Change::Committed(batch) = change else {
            return;
        };
        for record in batch.records.iter() {
            self.replica.fold(record);
            self.seq = record.seq;
        }
    }

    /// Folds everything published so far.
    fn drain(&mut self) {
        loop {
            match self.updates.try_recv() {
                Ok(change) => self.fold(&change),
                Err(TryRecvError::Empty) => return,
                Err(error) => panic!("the subscriber lost changes: {error}"),
            }
        }
    }

    /// Folds until the replica reflects revision `seq`, which a commit
    /// published.
    pub(super) async fn catch_up(&mut self, seq: u64) {
        while self.seq < seq {
            match self.updates.recv().await {
                Ok(change) => self.fold(&change),
                Err(error) => panic!("the subscriber lost changes: {error}"),
            }
        }
        assert_eq!(self.seq, seq, "a batch crossed a commit boundary");
    }

    /// Checks that folding reproduces `fresh`, a later baseline.
    pub(super) async fn agrees_with(&mut self, fresh: &Self) {
        self.catch_up(fresh.seq).await;
        assert_eq!(self.replica, fresh.replica);
    }
}

impl Write {
    async fn apply(&self, tx: &mut Tx<'_>, threads: &[ThreadId]) -> Result<(), Error> {
        let thread = |index: u8| threads[usize::from(index) % threads.len()].stored();
        match self {
            Self::AddProject(index) => {
                let path = PROJECTS[*index];
                sqlx::query(
                    "INSERT INTO projects (id, path, name, created_at) VALUES (?1, ?2, ?2, 0)",
                )
                .bind(ThreadId::new().stored())
                .bind(path)
                .execute(&mut **tx)
                .await?;
            }
            Self::RemoveProject(index) => {
                sqlx::query("DELETE FROM projects WHERE path = ?1")
                    .bind(PROJECTS[*index])
                    .execute(&mut **tx)
                    .await?;
            }
            Self::NewThread(project) => {
                sqlx::query(
                    "INSERT INTO threads (id, title, user_title, harness, cwd, project, updated_at)
                 VALUES (?1, 'sim', 0, 'echo', '/sim', ?2, 0)",
                )
                .bind(threads.last().map(|thread| thread.stored()))
                .bind(project.map(|index| PROJECTS[index]))
                .execute(&mut **tx)
                .await?;
            }
            Self::Worktree(index, path) => {
                sqlx::query("UPDATE threads SET worktree = ?2 WHERE id = ?1")
                    .bind(thread(*index))
                    .bind(path.map(|index| PROJECTS[index]))
                    .execute(&mut **tx)
                    .await?;
            }
            Self::AddOption(index) => {
                let thread = threads[usize::from(*index) % threads.len()];
                let mut observed = ObservedSession::load(tx, thread).await?;
                let id = format!("o{}", observed.options.len());
                observed.options.push(ConfigOption {
                    id,
                    name: "Option".to_owned(),
                    description: None,
                    category: None,
                    control: OptionControl::Select {
                        value: "a".to_owned(),
                        choices: vec![OptionChoice {
                            value: "a".to_owned(),
                            name: "A".to_owned(),
                            description: None,
                            group: None,
                            thinking: None,
                        }],
                    },
                });
                observed.save(tx, thread).await?;
            }
            Self::ClearOptions(index) => {
                let thread = threads[usize::from(*index) % threads.len()];
                let mut observed = ObservedSession::load(tx, thread).await?;
                observed.options.clear();
                observed.save(tx, thread).await?;
            }
            Self::AddCommand(index) => {
                let thread = threads[usize::from(*index) % threads.len()];
                let mut observed = ObservedSession::load(tx, thread).await?;
                let name = format!("c{}", observed.commands.len());
                observed.commands.push(SlashCommand {
                    name,
                    description: "Command".to_owned(),
                    hint: None,
                });
                observed.save(tx, thread).await?;
            }
            Self::Configure(index) => {
                let prompt = StoredPrompt::of(&Prompt::default())?;
                sqlx::query(
                    "INSERT INTO runs
                     (id, thread, kind, status, priority, configuration, prompt_json)
                     VALUES (?1, ?2, 'configure', 'queued', 0,
                             '{\"harness\":null,\"changes\":[{\"option\":\"o0\",\"value\":{\"select\":\"b\"}}]}',
                             ?3)",
                )
                .bind(ThreadId::new().stored())
                .bind(thread(*index))
                .bind(prompt.json())
                .execute(&mut **tx)
                .await?;
            }
            Self::Queue(index) => {
                let prompt = StoredPrompt::of(&Prompt::default())?;
                sqlx::query(
                    "INSERT INTO runs (id, thread, kind, status, prompt_json)
                     VALUES (?1, ?2, 'unprompted', 'queued', ?3)",
                )
                .bind(ThreadId::new().stored())
                .bind(thread(*index))
                .bind(prompt.json())
                .execute(&mut **tx)
                .await?;
            }
            Self::CancelQueued(index) => {
                sqlx::query(
                    "UPDATE runs SET status = 'cancelled' WHERE thread = ?1 AND status = 'queued'",
                )
                .bind(thread(*index))
                .execute(&mut **tx)
                .await?;
            }
            Self::Ask(index) => {
                let request = ThreadId::new().stored();
                let body = RequestBody::Question {
                    message: "sim".to_owned(),
                    fields: vec![QuestionField {
                        name: "f".to_owned(),
                        title: "Field".to_owned(),
                        description: None,
                        required: true,
                        kind: FieldKind::Text,
                        options: Vec::new(),
                    }],
                };
                let body_json = serde_json::to_string(&body).expect("encode request body");
                sqlx::query(
                    "INSERT INTO run_requests
                     (id, thread, run, created_at, body_json, state_kind)
                     SELECT ?1, thread, id, 0, ?2, 'pending'
                     FROM runs WHERE thread = ?3 ORDER BY seq DESC LIMIT 1",
                )
                .bind(&request)
                .bind(&body_json)
                .bind(thread(*index))
                .execute(&mut **tx)
                .await?;
            }
            Self::Answer(index) => {
                let fields = BTreeMap::from([("f".to_owned(), FormValue::Text("yes".to_owned()))]);
                let outcome_json = RequestStoredOutcome::Answered {
                    by: viz_protocol::AnsweredBy::User,
                    answer: RequestAnswer::Accept { fields },
                }
                .encode()?;
                let thread = thread(*index);
                sqlx::query(
                    "UPDATE run_requests SET state_kind = 'answered', settled_at = 0,
                     outcome_json = ?2
                     WHERE thread = ?1 AND state_kind = 'pending'",
                )
                .bind(&thread)
                .bind(&outcome_json)
                .execute(&mut **tx)
                .await?;
            }
            Self::Draft(index, text) => {
                let thread = thread(*index);
                let prompt = StoredPrompt::of(&Prompt {
                    text: text.clone(),
                    refs: vec![PromptRef::Link {
                        uri: "https://example.com".to_owned(),
                        name: text.clone(),
                        title: None,
                    }],
                })?;
                sqlx::query(
                    "INSERT INTO drafts (id, prompt_json, updated_at)
                     VALUES (?1, ?2, 0)
                     ON CONFLICT (id) DO UPDATE SET prompt_json = excluded.prompt_json",
                )
                .bind(&thread)
                .bind(prompt.json())
                .execute(&mut **tx)
                .await?;
            }
            Self::DeleteDraft(index) => {
                sqlx::query("DELETE FROM drafts WHERE id = ?1")
                    .bind(thread(*index))
                    .execute(&mut **tx)
                    .await?;
            }
            Self::Delegate(parent, child) => {
                sqlx::query(
                    "INSERT INTO delegated_runs
                     (id, parent, environment, title, child, started, status)
                     VALUES (?1, ?2, 'test', 'sim', ?3, 1, 'running')",
                )
                .bind(ThreadId::new().stored())
                .bind(thread(*parent))
                .bind(thread(*child))
                .execute(&mut **tx)
                .await?;
            }
            Self::FinishDelegations(index) => {
                let outcome = DelegationOutcome::Completed {
                    result: Some("done".to_owned()),
                };
                let outcome_status = outcome.status_name();
                let outcome_json = outcome.encode()?;
                sqlx::query(
                    "UPDATE delegated_runs SET status = ?2, outcome_json = ?3
                     WHERE parent = ?1 AND status = 'running'",
                )
                .bind(thread(*index))
                .bind(outcome_status)
                .bind(outcome_json)
                .execute(&mut **tx)
                .await?;
            }
            Self::DeleteThread(index) => {
                sqlx::query("DELETE FROM threads WHERE id = ?1")
                    .bind(thread(*index))
                    .execute(&mut **tx)
                    .await?;
            }
        }
        Ok(())
    }
}

async fn run(steps: Vec<Step>) {
    let mut sim = Sim::open().await;
    let mut threads = vec![ThreadId::new()];
    assert!(
        sim.write(Write::NewThread(None), threads.clone(), true)
            .await
    );
    let mut subscriber = sim.baseline().await;
    for step in steps {
        let (write, commit) = match step {
            Step::Resubscribe => {
                subscriber = sim.baseline().await;
                continue;
            }
            Step::Restart => {
                sim = sim.restart().await.0;
                subscriber = sim.baseline().await;
                continue;
            }
            Step::Commit(write) => (write, true),
            Step::RolledBack(write) => (write, false),
        };
        if matches!(write, Write::NewThread(_)) {
            threads.push(ThreadId::new());
        }
        if !sim.write(write, threads.clone(), commit).await {
            assert!(
                matches!(subscriber.updates.try_recv(), Err(TryRecvError::Empty)),
                "a write that rolled back published"
            );
        }
        subscriber.drain();
        let fresh = sim.baseline().await;
        subscriber.agrees_with(&fresh).await;
    }
    sim.ws.shutdown().await;
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Folding every published record reproduces what a fresh baseline
    /// reads, through rollbacks, cascading deletes, resubscription and
    /// restart.
    #[test]
    fn folded_records_equal_a_fresh_baseline(steps in proptest::collection::vec(step(), 1..24)) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(run(steps));
    }
}
