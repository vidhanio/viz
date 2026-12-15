//! Incremental projection agrees with a fresh baseline.
//!
//! Generated writes run through the real writer and, where one exists, the
//! storage helper the server itself writes with, so its dirty marks,
//! foreign-key cascades and the writer's projection all take part. A
//! synthetic row with no helper marks what it changes as a helper would. A
//! replica folds every published record. After each step it must equal a
//! baseline read from scratch, including after a write rolls back, after the
//! subscriber starts again from a new baseline, and after the server restarts.
//! The replica and baseline here also serve the state-machine simulation, which
//! drives a live harness.

use std::collections::BTreeMap;

use proptest::prelude::*;
use viz_protocol::{
    AnsweredBy, ChildThread, Draft, DraftId, DraftSummary, FieldKind, FormValue, OptionChange,
    OptionValue, Project, Prompt, PromptRef, QuestionField, RequestAnswer, RequestBody,
    ThreadChange, ThreadId, ThreadState, ThreadSummary, WorkspaceChange,
};
use viz_server::test_util::{ChangeBatch, ChangeStream, TestError, TestRecord, TestTx};

use super::support::Sim;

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
struct Replica {
    projects: BTreeMap<String, Project>,
    threads: BTreeMap<ThreadId, ThreadSummary>,
    children: BTreeMap<ThreadId, ChildThread>,
    drafts: BTreeMap<DraftId, DraftSummary>,
    states: BTreeMap<ThreadId, ThreadState>,
}

impl Replica {
    fn apply(&mut self, change: WorkspaceChange) -> Result<(), &'static str> {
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
            WorkspaceChange::Resync => return Err("a commit published a resync"),
        }
        Ok(())
    }

    /// Applies one decoded record.
    fn fold(&mut self, record: TestRecord) -> Result<(), &'static str> {
        match record {
            TestRecord::Directory(change) => self.apply(change),
            TestRecord::Thread { thread, change } => {
                match change {
                    ThreadChange::State(state) => {
                        self.states.insert(thread, *state);
                    }
                    ThreadChange::Reset => {
                        self.states.remove(&thread);
                    }
                    ThreadChange::Upsert(_) | ThreadChange::Live(_) | ThreadChange::Notice(_) => {}
                }
                Ok(())
            }
        }
    }
}

/// A subscriber: its replica, the revision it reflects, and the stream it
/// folds from.
pub struct Subscriber {
    replica: Replica,
    seq: u64,
    updates: ChangeStream,
}

impl Sim {
    /// A fresh baseline of everything the fold covers, read from a snapshot
    /// pinned at one published revision, so it is consistent while a live
    /// harness keeps writing.
    pub async fn baseline(&self) -> Subscriber {
        let baseline = self.inner.baseline().await.expect("a baseline");
        let mut replica = Replica::default();
        for project in baseline.projects {
            replica.projects.insert(project.path.clone(), project);
        }
        for thread in baseline.threads {
            replica.threads.insert(thread.id, thread);
        }
        for child in baseline.children {
            replica.children.insert(child.id, child);
        }
        for draft in baseline.drafts {
            replica.drafts.insert(draft.id, draft);
        }
        replica.states = baseline.states;
        Subscriber {
            replica,
            seq: baseline.seq,
            updates: baseline.changes,
        }
    }

    /// Runs `write`, then rolls it back unless `commit`. Returns whether it
    /// committed: a generated write may also fail on its own.
    async fn write(&self, write: Write, threads: Vec<ThreadId>, commit: bool) -> bool {
        self.inner
            .write(move |mut tx| async move {
                write.apply(&mut tx, &threads).await?;
                if commit {
                    tx.commit(())
                } else {
                    Err(TestError::invalid("rolled back"))
                }
            })
            .await
            .is_ok()
    }
}

impl Subscriber {
    fn fold(&mut self, batch: ChangeBatch) {
        for record in batch.records {
            self.replica
                .fold(record.record)
                .expect("a published record applies");
            self.seq = record.seq;
        }
    }

    /// Folds everything published so far.
    fn drain(&mut self) {
        loop {
            match self
                .updates
                .try_next()
                .expect("the subscriber lost changes")
            {
                Some(batch) => self.fold(batch),
                None => return,
            }
        }
    }

    /// Folds until the replica reflects revision `seq`, which a commit
    /// published.
    pub async fn catch_up(&mut self, seq: u64) {
        while self.seq < seq {
            let batch = self
                .updates
                .next()
                .await
                .expect("the subscriber lost changes");
            self.fold(batch);
        }
        assert_eq!(self.seq, seq, "a batch crossed a commit boundary");
    }

    /// Checks that folding reproduces `fresh`, a later baseline.
    pub async fn agrees_with(&mut self, fresh: &Self) {
        self.catch_up(fresh.seq).await;
        assert_eq!(self.replica, fresh.replica);
    }
}

impl Write {
    async fn apply(&self, tx: &mut TestTx, threads: &[ThreadId]) -> Result<(), TestError> {
        let thread = |index: u8| threads[usize::from(index) % threads.len()];
        match self {
            Self::AddProject(index) => {
                let path = PROJECTS[*index];
                tx.insert_project(path, path).await?;
            }
            Self::RemoveProject(index) => {
                tx.delete_project(PROJECTS[*index]).await?;
            }
            Self::NewThread(project) => {
                let id = *threads.last().expect("the thread to create");
                tx.create_thread(id, "echo", "/sim", project.map(|index| PROJECTS[index]))
                    .await?;
            }
            Self::Worktree(index, path) => {
                tx.set_worktree(thread(*index), path.map(|index| PROJECTS[index]))
                    .await?;
            }
            Self::AddOption(index) => {
                tx.add_option(thread(*index)).await?;
            }
            Self::ClearOptions(index) => {
                tx.clear_options(thread(*index)).await?;
            }
            Self::AddCommand(index) => {
                tx.add_command(thread(*index)).await?;
            }
            Self::Configure(index) => {
                tx.enqueue_configuration(
                    thread(*index),
                    None,
                    vec![OptionChange {
                        option: "o0".to_owned(),
                        value: OptionValue::Select("b".to_owned()),
                    }],
                )
                .await?;
            }
            Self::Queue(index) => {
                tx.queue_unprompted(thread(*index), &Prompt::default())
                    .await?;
            }
            Self::CancelQueued(index) => {
                tx.cancel_queued(thread(*index)).await?;
            }
            Self::Ask(index) => {
                tx.ask(
                    thread(*index),
                    RequestBody::Question {
                        message: "sim".to_owned(),
                        fields: vec![QuestionField {
                            name: "f".to_owned(),
                            title: "Field".to_owned(),
                            description: None,
                            required: true,
                            kind: FieldKind::Text,
                            options: Vec::new(),
                        }],
                    },
                )
                .await?;
            }
            Self::Answer(index) => {
                let fields = BTreeMap::from([("f".to_owned(), FormValue::Text("yes".to_owned()))]);
                tx.answer(
                    thread(*index),
                    AnsweredBy::User,
                    RequestAnswer::Accept { fields },
                )
                .await?;
            }
            Self::Draft(index, text) => {
                tx.set_draft(Draft {
                    id: DraftId::for_thread(thread(*index)),
                    prompt: Prompt {
                        text: text.clone(),
                        refs: vec![PromptRef::Link {
                            uri: "https://example.com".to_owned(),
                            name: text.clone(),
                            title: None,
                        }],
                    },
                    updated_at: 0,
                })
                .await?;
            }
            Self::DeleteDraft(index) => {
                tx.delete_draft(thread(*index)).await?;
            }
            Self::Delegate(parent, child) => {
                tx.delegate(thread(*parent), thread(*child)).await?;
            }
            Self::FinishDelegations(index) => {
                tx.finish_delegations(thread(*index)).await?;
            }
            Self::DeleteThread(index) => {
                tx.delete_thread(thread(*index)).await?;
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
                matches!(subscriber.updates.try_next(), Ok(None)),
                "a write that rolled back published"
            );
        }
        subscriber.drain();
        let fresh = sim.baseline().await;
        subscriber.agrees_with(&fresh).await;
    }
    sim.shutdown().await;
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
