//! Thread execution against the real `echo_acp.py` fixture harness.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one fixture workflow whose steps read in order"
)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{broadcast, mpsc};
use viz_acp::HarnessConfig;
use viz_protocol::{
    AttachmentInput, DeltaKind, EntryData, Event, NoticeLevel, Patch, PermissionKind,
    PermissionPolicy, Prompt, Question, QuestionAnswer, RequestId, ThreadId, ThreadLiveState,
    TurnOrigin, TurnOutcome, TurnStatus, TurnSummary, WaitOutcome,
};
use viz_server::{
    store::{NewThread, Store, StoreError, ThreadPatch},
    threads::{
        DEFAULT_CANCEL_GRACE, DEFAULT_IDLE_TIMEOUT, Subscription, Threads, ThreadsConfig,
        ThreadsError, TurnFinished, TurnInput, TurnTyping, TypingGuard,
    },
};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../viz/tests/fixtures/echo_acp.py"
);
const PATIENCE: Duration = Duration::from_secs(20);

fn fixture(vars: &[&str]) -> HarnessConfig {
    let args = vars
        .iter()
        .copied()
        .chain(["python3", FIXTURE])
        .map(str::to_owned)
        .collect();
    HarnessConfig {
        name: None,
        command: "env".to_owned(),
        args,
        env: BTreeMap::new(),
        model: None,
        effort: None,
        permissions: PermissionPolicy::Ask,
    }
}

fn harnesses(vars: &[&str]) -> BTreeMap<String, HarnessConfig> {
    BTreeMap::from([("echo".to_owned(), fixture(vars))])
}

fn config(vars: &[&str]) -> ThreadsConfig {
    ThreadsConfig {
        harnesses: harnesses(vars),
        default_harness: Some("echo".to_owned()),
        bot_permissions: BTreeMap::new(),
        finished: None,
        idle_timeout: DEFAULT_IDLE_TIMEOUT,
        cancel_grace: DEFAULT_CANCEL_GRACE,
    }
}

fn user(text: &str) -> TurnInput {
    TurnInput {
        prompt: Prompt {
            text: text.to_owned(),
            attachments: Vec::new(),
        },
        origin: TurnOrigin::User,
        reply_to: None,
    }
}

fn permission_choice(option_id: &str) -> QuestionAnswer {
    QuestionAnswer::Permission {
        option_id: option_id.to_owned(),
    }
}

struct Sandbox {
    dir: TempDir,
    store: Store,
    threads: Threads,
    cwd: PathBuf,
}

impl Sandbox {
    async fn open(vars: &[&str]) -> Self {
        Self::open_config(vars, |_config| {}).await
    }

    async fn open_config(vars: &[&str], tweak: impl FnOnce(&mut ThreadsConfig)) -> Self {
        let dir = TempDir::new().expect("create temporary directory");
        let cwd = dir.path().join("work");
        std::fs::create_dir(&cwd).expect("create working directory");
        let store = Store::open(dir.path().join("viz.sqlite"))
            .await
            .expect("open store");
        let mut threads_config = config(vars);
        tweak(&mut threads_config);
        let threads = Threads::new(store.clone(), threads_config);
        Self {
            dir,
            store,
            threads,
            cwd,
        }
    }

    fn thread(&self) -> NewThread {
        let mut thread = NewThread::new(self.cwd.to_string_lossy(), self.cwd.to_string_lossy());
        thread.harness = Some("echo".to_owned());
        thread
    }

    async fn launch(&self, title: &str) -> ThreadId {
        let mut thread = self.thread();
        thread.title = title.to_owned();
        self.threads
            .launch(thread, None)
            .await
            .expect("launch thread")
            .summary
            .id
    }

    fn gate(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    async fn wait_for(&self, path: &Path) {
        let created = tokio::time::timeout(PATIENCE, async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(created.is_ok(), "{} was not created", path.display());
    }
}

fn started(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.started", path.display()))
}

async fn next_event(subscription: &mut Subscription) -> Event {
    tokio::time::timeout(PATIENCE, subscription.events.recv())
        .await
        .expect("event before timeout")
        .expect("event stream open")
}

fn drain_receiver(events: &mut broadcast::Receiver<Event>) -> Vec<Event> {
    let mut drained = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => drained.push(event),
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                assert_eq!(skipped, 0, "event stream lagged");
                return drained;
            }
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                return drained;
            }
        }
    }
}

fn drain_events(subscription: &mut Subscription) -> Vec<Event> {
    drain_receiver(&mut subscription.events)
}

#[expect(
    clippy::panic,
    reason = "test helper reports an unexpected wait outcome"
)]
fn completed(outcome: WaitOutcome) -> (TurnOutcome, Option<String>, Option<String>) {
    match outcome {
        WaitOutcome::Completed {
            status,
            answer,
            error,
        } => (status, answer, error),
        WaitOutcome::WaitingQuestion { question } => {
            panic!(
                "expected completed outcome, got question {}",
                question.message()
            )
        }
        WaitOutcome::Timeout => panic!("expected completed outcome, got timeout"),
    }
}

#[expect(
    clippy::panic,
    reason = "test helper reports an unexpected wait outcome"
)]
fn waiting_question(outcome: WaitOutcome) -> Question {
    match outcome {
        WaitOutcome::WaitingQuestion { question } => question,
        WaitOutcome::Completed { answer, .. } => {
            panic!("expected WaitingQuestion, got completed {answer:?}")
        }
        WaitOutcome::Timeout => panic!("expected WaitingQuestion, got timeout"),
    }
}

async fn turn_statuses(store: &Store, thread_id: &ThreadId) -> Vec<TurnStatus> {
    store
        .list_turns(thread_id.clone())
        .await
        .expect("list turns")
        .into_iter()
        .map(|turn| turn.status)
        .collect()
}

async fn send(threads: &Threads, thread_id: &ThreadId, text: &str) -> TurnSummary {
    threads
        .send(thread_id.clone(), user(text))
        .await
        .expect("send prompt")
}

async fn wait_settled(threads: &Threads, thread_id: &ThreadId) -> WaitOutcome {
    tokio::time::timeout(PATIENCE, threads.wait(thread_id.clone(), None))
        .await
        .expect("wait before timeout")
        .expect("wait succeeded")
}

fn session_id(answer: &str) -> String {
    answer
        .rsplit_once("session=")
        .expect("session id answer")
        .1
        .trim()
        .to_owned()
}

fn prompt_log(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|value| value["prompt"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn send_runs_turns_fifo_and_wait_reports_the_latest_answer() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("fifo").await;
    let gate = sandbox.gate("fifo");
    let first = send(
        &sandbox.threads,
        &thread_id,
        &format!("hold {}", gate.display()),
    )
    .await;
    assert_eq!(first.status, TurnStatus::Queued);
    assert_eq!(first.thread_id, thread_id);
    sandbox.wait_for(&started(&gate)).await;
    let second = send(&sandbox.threads, &thread_id, "second").await;
    let third = send(&sandbox.threads, &thread_id, "third").await;
    assert_eq!(second.status, TurnStatus::Queued);
    assert_eq!(third.status, TurnStatus::Queued);
    assert_eq!(
        turn_statuses(&sandbox.store, &thread_id).await,
        [TurnStatus::Running, TurnStatus::Queued, TurnStatus::Queued]
    );
    std::fs::write(&gate, "go").expect("release hold");
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("echo: third".to_owned()),
            error: None,
        }
    );
    assert_eq!(
        turn_statuses(&sandbox.store, &thread_id).await,
        [
            TurnStatus::Completed,
            TurnStatus::Completed,
            TurnStatus::Completed
        ]
    );
    let entries = sandbox
        .store
        .read_all_entries(thread_id)
        .await
        .expect("read entries");
    let text: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match &entry.data {
            EntryData::Text { text } => Some(text.as_str()),
            EntryData::Prompt { .. }
            | EntryData::Thought { .. }
            | EntryData::Tool(_)
            | EntryData::Error { .. }
            | EntryData::Compaction { .. }
            | EntryData::TaskResult { .. } => None,
        })
        .collect();
    assert_eq!(
        text,
        [
            format!("echo: hold {}", gate.display()).as_str(),
            "echo: second",
            "echo: third"
        ]
    );
}

#[tokio::test]
async fn cancel_queued_removes_only_the_queued_turn() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("cancel-queued").await;
    let gate = sandbox.gate("cancel-queued");
    let _first = send(
        &sandbox.threads,
        &thread_id,
        &format!("hold {}", gate.display()),
    )
    .await;
    sandbox.wait_for(&started(&gate)).await;
    let second = send(&sandbox.threads, &thread_id, "second").await;
    let third = send(&sandbox.threads, &thread_id, "third").await;
    let cancelled = sandbox
        .threads
        .cancel_queued(thread_id.clone(), second.id.clone())
        .await
        .expect("cancel queued");
    assert_eq!(cancelled.status, TurnStatus::Cancelled);
    assert_eq!(cancelled.id, second.id);
    assert_eq!(
        turn_statuses(&sandbox.store, &thread_id).await,
        [
            TurnStatus::Running,
            TurnStatus::Cancelled,
            TurnStatus::Queued
        ]
    );
    assert_eq!(
        sandbox
            .threads
            .cancel_queued(thread_id.clone(), third.id.clone())
            .await
            .expect("cancel queued")
            .status,
        TurnStatus::Cancelled
    );
    let fourth = send(&sandbox.threads, &thread_id, "fourth").await;
    assert_eq!(fourth.status, TurnStatus::Queued);
    assert_eq!(
        turn_statuses(&sandbox.store, &thread_id).await,
        [
            TurnStatus::Running,
            TurnStatus::Cancelled,
            TurnStatus::Cancelled,
            TurnStatus::Queued
        ]
    );
    std::fs::write(&gate, "go").expect("release hold");
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("echo: fourth".to_owned()),
            error: None,
        }
    );
    let turns = sandbox
        .store
        .list_turns(thread_id.clone())
        .await
        .expect("list turns");
    assert_eq!(turns[1].status, TurnStatus::Cancelled);
    assert!(turns[1].ended_at.is_some());
    assert_eq!(
        sandbox
            .store
            .read_all_entries(thread_id)
            .await
            .expect("read entries")
            .iter()
            .filter(|entry| matches!(entry.data, EntryData::Prompt { .. }))
            .count(),
        2,
        "cancelled turns never start"
    );
}

#[tokio::test]
async fn deltas_stream_before_durable_entries_and_do_not_write_sqlite() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("stream").await;
    let mut subscription = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe");
    let gate = sandbox.gate("stream");
    let _turn = send(
        &sandbox.threads,
        &thread_id,
        &format!("partial-prose {}", gate.display()),
    )
    .await;
    let first_gate = sandbox.gate("stream-0");
    sandbox.wait_for(&started(&first_gate)).await;
    let mut seen = Vec::new();
    let mut streamed = String::new();
    while !streamed.contains("before ") {
        let event = next_event(&mut subscription).await;
        if let Event::StreamDelta {
            kind: DeltaKind::Text,
            chunk,
            ..
        } = &event
        {
            streamed.push_str(chunk);
        }
        seen.push(event);
    }
    assert!(!seen.iter().any(|event| matches!(
        event,
        Event::EntryUpserted { entry } if matches!(entry.data, EntryData::Text { .. })
    )));
    let stored = sandbox
        .store
        .read_all_entries(thread_id.clone())
        .await
        .expect("read entries");
    assert!(
        !stored
            .iter()
            .any(|entry| matches!(entry.data, EntryData::Text { .. })),
        "streaming deltas must not write SQLite"
    );
    std::fs::write(&first_gate, "go").expect("release first hold");
    sandbox.wait_for(&sandbox.gate("stream-1.started")).await;
    std::fs::write(sandbox.gate("stream-1"), "go").expect("release second hold");
    let expected = format!("before the crashecho: partial-prose {}", gate.display());
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some(expected.clone()),
            error: None,
        }
    );
    seen.extend(drain_events(&mut subscription));
    let (entry_id, text) = seen
        .iter()
        .find_map(|event| {
            if let Event::EntryUpserted { entry } = event
                && let EntryData::Text { text } = &entry.data
            {
                return Some((entry.id.clone(), text.clone()));
            }
            None
        })
        .expect("durable text entry");
    assert_eq!(text, expected);
    let durable = seen
        .iter()
        .position(|event| matches!(event, Event::EntryUpserted { entry } if entry.id == entry_id))
        .expect("durable position");
    let last_delta = seen
        .iter()
        .rposition(
            |event| matches!(event, Event::StreamDelta { entry_id: id, .. } if id == &entry_id),
        )
        .expect("streamed delta");
    assert!(
        last_delta < durable,
        "deltas must precede the durable entry"
    );
    assert!(seen.iter().any(|event| matches!(
        event,
        Event::ThreadLive {
            state: ThreadLiveState::Working,
            ..
        }
    )));
}

#[tokio::test]
async fn stop_cancels_the_running_turn() {
    let (finished_tx, mut finished) = mpsc::unbounded_channel();
    let sandbox = Sandbox::open_config(&[], move |config| {
        config.finished = Some(finished_tx);
    })
    .await;
    let thread_id = sandbox.launch("stop").await;
    let mut subscription = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe");
    let _turn = send(&sandbox.threads, &thread_id, "wait-cancel").await;
    loop {
        if let Event::StreamDelta { chunk, .. } = next_event(&mut subscription).await
            && chunk.contains("waiting")
        {
            break;
        }
    }
    sandbox.threads.stop(thread_id.clone()).await.expect("stop");
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Cancelled,
            answer: Some("waiting".to_owned()),
            error: None,
        }
    );
    assert_eq!(
        turn_statuses(&sandbox.store, &thread_id).await,
        [TurnStatus::Cancelled]
    );
    let notification = tokio::time::timeout(PATIENCE, finished.recv())
        .await
        .expect("turn finished before timeout")
        .expect("finished stream open");
    assert_eq!(notification.turn.status, TurnStatus::Cancelled);
    assert_eq!(notification.outcome, TurnOutcome::Cancelled);
    assert_eq!(notification.answer.as_deref(), Some("waiting"));
    assert_eq!(notification.reply_to, None);
}

#[tokio::test]
async fn question_answer_roundtrip_and_wait_outcomes() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("question").await;
    let mut subscription = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe");
    let _turn = send(&sandbox.threads, &thread_id, "ask").await;
    let question = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(question.message(), "Which color?");
    let Question::Form { fields, .. } = &question else {
        panic!("expected a form question");
    };
    assert_eq!(fields[0].id, "color");
    let pending_events = drain_events(&mut subscription);
    assert!(pending_events.iter().any(|event| matches!(
        event,
        Event::ThreadLive {
            state: ThreadLiveState::WaitingQuestion { question: waiting },
            ..
        } if waiting.id() == question.id()
    )));
    assert!(matches!(
        sandbox
            .threads
            .answer_question(
                thread_id.clone(),
                question.id().clone(),
                QuestionAnswer::Accept {
                    fields: BTreeMap::new()
                },
            )
            .await,
        Err(ThreadsError::InvalidAnswer(_))
    ));
    let again = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(again.id(), question.id());
    sandbox
        .threads
        .answer_question(
            thread_id.clone(),
            question.id().clone(),
            QuestionAnswer::Accept {
                fields: BTreeMap::from([("color".to_owned(), json!("red"))]),
            },
        )
        .await
        .expect("answer");
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("echo: color red".to_owned()),
            error: None,
        }
    );
    assert!(matches!(
        sandbox
            .threads
            .answer_question(thread_id.clone(), RequestId::new(), QuestionAnswer::Decline,)
            .await,
        Err(ThreadsError::NoQuestion(_))
    ));
}

#[tokio::test]
async fn wait_times_out_while_the_turn_is_still_running() {
    let sandbox = Sandbox::open(&[]).await;
    let gate = sandbox.gate("timeout");
    let thread = sandbox.thread();
    let stored = sandbox
        .threads
        .launch(thread, Some(user(&format!("hold {}", gate.display()))))
        .await
        .expect("launch");
    let thread_id = stored.summary.id;
    sandbox.wait_for(&started(&gate)).await;
    assert_eq!(
        sandbox
            .threads
            .wait(thread_id.clone(), Some(Duration::from_millis(50)))
            .await
            .expect("wait"),
        WaitOutcome::Timeout
    );
    assert_eq!(
        turn_statuses(&sandbox.store, &thread_id).await,
        [TurnStatus::Running]
    );
    std::fs::write(&gate, "go").expect("release hold");
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some(format!("echo: hold {}", gate.display())),
            error: None,
        }
    );
    assert_eq!(
        sandbox
            .threads
            .wait(thread_id.clone(), Some(Duration::from_millis(50)))
            .await
            .expect("wait idle"),
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some(format!("echo: hold {}", gate.display())),
            error: None,
        }
    );
}

#[tokio::test]
async fn crash_fails_the_turn_and_the_next_turn_reopens_with_a_seeded_session() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("crash").await;
    let first = send(&sandbox.threads, &thread_id, "session-id").await;
    assert_eq!(first.status, TurnStatus::Queued);
    let (_, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert!(answer.is_some());
    let first_session = sandbox
        .store
        .get_thread(thread_id.clone())
        .await
        .expect("get thread")
        .expect("thread exists")
        .session_id;
    assert!(
        first_session
            .as_deref()
            .is_some_and(|id| id.starts_with("echo-"))
    );
    let _crash = send(&sandbox.threads, &thread_id, "crash").await;
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Failed);
    assert_eq!(answer.as_deref(), Some("before crash"));
    let error = error.expect("failed turn keeps an error");
    assert!(
        error.contains("fixture crashed") || error.contains("exit status"),
        "unexpected error: {error}"
    );
    assert_eq!(
        sandbox
            .store
            .get_thread(thread_id.clone())
            .await
            .expect("get thread")
            .expect("thread exists")
            .session_id,
        first_session
    );
    let _next = send(&sandbox.threads, &thread_id, "after").await;
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(error, None);
    let answer = answer.expect("answer");
    assert!(answer.contains("</context>\n\nafter"), "{answer}");
    assert!(
        answer.contains("before crash"),
        "fresh session must be seeded from the transcript: {answer}"
    );
    assert!(
        sandbox
            .store
            .read_all_entries(thread_id)
            .await
            .expect("read entries")
            .iter()
            .any(|entry| matches!(&entry.data, EntryData::Text { text } if text == "before crash"))
    );
}

#[tokio::test]
async fn resume_uses_the_stored_session_id() {
    let sandbox = Sandbox::open(&["ECHO_ACP_RESUME=load"]).await;
    let thread_id = sandbox.launch("resume").await;
    let _ = send(&sandbox.threads, &thread_id, "session-id").await;
    let (_, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    let answer = answer.expect("session id answer");
    assert!(answer.starts_with("echo: session=echo-"), "{answer}");
    let session_id = sandbox
        .store
        .get_thread(thread_id.clone())
        .await
        .expect("get thread")
        .expect("thread exists")
        .session_id;
    assert!(session_id.is_some());
    let _ = send(&sandbox.threads, &thread_id, "crash").await;
    let (status, _, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Failed);
    let _ = send(&sandbox.threads, &thread_id, "restored-by").await;
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("echo: restored=load".to_owned()),
            error: None,
        }
    );
    assert_eq!(
        sandbox
            .store
            .get_thread(thread_id)
            .await
            .expect("get thread")
            .expect("thread exists")
            .session_id,
        session_id
    );
}

#[tokio::test]
async fn switching_model_clears_the_session_id_and_reopens() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("switch").await;
    let _ = send(&sandbox.threads, &thread_id, "session-id").await;
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    let old_session = sandbox
        .store
        .get_thread(thread_id.clone())
        .await
        .expect("get thread")
        .expect("thread exists")
        .session_id;
    assert!(old_session.is_some());
    let updated = sandbox
        .threads
        .update(
            thread_id.clone(),
            ThreadPatch {
                model: Patch::Set("deep".to_owned()),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("update model");
    assert_eq!(updated.session_id, None);
    let _ = send(&sandbox.threads, &thread_id, "configured").await;
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(error, None);
    let answer = answer.expect("answer");
    assert!(answer.contains("deep/high"), "{answer}");
    let new_session = sandbox
        .store
        .get_thread(thread_id)
        .await
        .expect("get thread")
        .expect("thread exists")
        .session_id;
    assert!(new_session.is_some());
    assert_ne!(new_session, old_session);
}

#[tokio::test]
async fn bot_origin_and_reply_target_survive_turn_finished() {
    let (finished_tx, mut finished) = mpsc::unbounded_channel();
    let sandbox = Sandbox::open_config(&[], move |config| {
        config.finished = Some(finished_tx);
    })
    .await;
    let thread_id = sandbox.launch("bot").await;
    sandbox
        .threads
        .send(
            thread_id.clone(),
            TurnInput {
                prompt: Prompt {
                    text: "from discord".to_owned(),
                    attachments: Vec::new(),
                },
                origin: TurnOrigin::Discord,
                reply_to: Some("channel-1".to_owned()),
            },
        )
        .await
        .expect("send");
    let notification: TurnFinished = tokio::time::timeout(PATIENCE, finished.recv())
        .await
        .expect("finished notification")
        .expect("finished stream open");
    assert_eq!(notification.thread_id, thread_id);
    assert_eq!(notification.turn.thread_id, thread_id);
    assert_eq!(notification.turn.status, TurnStatus::Completed);
    assert_eq!(notification.turn.origin, TurnOrigin::Discord);
    assert_eq!(notification.outcome, TurnOutcome::Completed);
    assert_eq!(notification.reply_to.as_deref(), Some("channel-1"));
    assert_eq!(notification.answer.as_deref(), Some("echo: from discord"));
    assert!(
        sandbox
            .store
            .read_all_entries(thread_id)
            .await
            .expect("read entries")
            .iter()
            .any(|entry| matches!(
                &entry.data,
                EntryData::Prompt {
                    origin: TurnOrigin::Discord,
                    ..
                }
            ))
    );
}

#[tokio::test]
async fn crash_with_queued_successor_retries_once_and_runs_successor() {
    let dir = TempDir::new().expect("temporary directory");
    let cwd = dir.path().join("work");
    std::fs::create_dir(&cwd).expect("create working directory");
    let log = dir.path().join("prompts.jsonl");
    let log_var = format!("ECHO_ACP_PROMPT_LOG={}", log.display());
    let store = Store::open(dir.path().join("viz.sqlite"))
        .await
        .expect("open store");
    let (finished_tx, mut finished) = mpsc::unbounded_channel();
    let mut threads_config = config(&[&log_var]);
    threads_config.finished = Some(finished_tx);
    let threads = Threads::new(store.clone(), threads_config);
    let mut thread = NewThread::new(cwd.to_string_lossy(), cwd.to_string_lossy());
    thread.harness = Some("echo".to_owned());
    let thread_id = threads
        .launch(thread, None)
        .await
        .expect("launch")
        .summary
        .id;
    let _ = send(&threads, &thread_id, "crash").await;
    let _ = send(&threads, &thread_id, "session-id").await;
    let (status, answer, error) = completed(wait_settled(&threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(error, None);
    let answer = answer.expect("successor answer");
    let session = session_id(&answer);
    let turns = store.list_turns(thread_id.clone()).await.expect("turns");
    assert_eq!(
        turns.iter().map(|turn| turn.status).collect::<Vec<_>>(),
        [TurnStatus::Failed, TurnStatus::Completed]
    );
    assert!(turns[0].error.is_some());
    assert_eq!(
        store
            .get_thread(thread_id)
            .await
            .expect("get thread")
            .expect("thread")
            .session_id
            .as_deref(),
        Some(session.as_str())
    );
    let first = tokio::time::timeout(PATIENCE, finished.recv())
        .await
        .expect("first completion")
        .expect("finished open");
    assert_eq!(first.outcome, TurnOutcome::Failed);
    let second = tokio::time::timeout(PATIENCE, finished.recv())
        .await
        .expect("second completion")
        .expect("finished open");
    assert_eq!(second.outcome, TurnOutcome::Completed);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), finished.recv())
            .await
            .is_err(),
        "no extra completion"
    );
    let logged = prompt_log(&log);
    assert_eq!(logged.len(), 2, "{logged:?}");
    assert!(logged[0].contains("crash"), "{logged:?}");
    assert!(logged[1].contains("session-id"), "{logged:?}");
}

#[tokio::test]
async fn restart_drains_queued_turns_after_marking_running_interrupted() {
    let dir = TempDir::new().expect("temporary directory");
    let cwd = dir.path().join("work");
    std::fs::create_dir(&cwd).expect("create working directory");
    let log = dir.path().join("prompts.jsonl");
    let log_var = format!("ECHO_ACP_PROMPT_LOG={}", log.display());
    let store = Store::open(dir.path().join("viz.sqlite"))
        .await
        .expect("open store");
    let mut thread = NewThread::new(cwd.to_string_lossy(), cwd.to_string_lossy());
    thread.harness = Some("echo".to_owned());
    let thread_id = store
        .create_thread(thread)
        .await
        .expect("create thread")
        .summary
        .id;
    let prompt = |text: &str| Prompt {
        text: text.to_owned(),
        attachments: Vec::new(),
    };
    let first = store
        .enqueue_turn(thread_id.clone(), prompt("never"), TurnOrigin::User, None)
        .await
        .expect("enqueue first");
    let second = store
        .enqueue_turn(thread_id.clone(), prompt("second"), TurnOrigin::User, None)
        .await
        .expect("enqueue second");
    let started = store
        .start_next_turn(thread_id.clone())
        .await
        .expect("start")
        .expect("started");
    assert_eq!(started.summary.id, first.id);
    assert_eq!(store.mark_running_interrupted().await.expect("mark"), 1);
    let threads = Threads::new(store.clone(), config(&[&log_var]));
    threads.drain_all().await.expect("drain all");
    assert_eq!(
        wait_settled(&threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("echo: second".to_owned()),
            error: None,
        }
    );
    let turns = store.list_turns(thread_id).await.expect("turns");
    assert_eq!(
        turns.iter().map(|turn| turn.status).collect::<Vec<_>>(),
        [TurnStatus::Interrupted, TurnStatus::Completed]
    );
    assert_eq!(turns[1].id, second.id);
    let logged = prompt_log(&log);
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0], "second");
}

#[tokio::test]
async fn stop_during_held_open_cancels_locally_and_runs_next_turn() {
    let dir = TempDir::new().expect("temporary directory");
    let cwd = dir.path().join("work");
    std::fs::create_dir(&cwd).expect("create working directory");
    let hold = dir.path().join("open-hold");
    let log = dir.path().join("prompts.jsonl");
    let hold_var = format!("ECHO_ACP_HOLD_OPEN={}", hold.display());
    let log_var = format!("ECHO_ACP_PROMPT_LOG={}", log.display());
    let store = Store::open(dir.path().join("viz.sqlite"))
        .await
        .expect("open store");
    let threads = Threads::new(store.clone(), config(&[&hold_var, &log_var]));
    let mut thread = NewThread::new(cwd.to_string_lossy(), cwd.to_string_lossy());
    thread.harness = Some("echo".to_owned());
    let thread_id = threads
        .launch(thread, None)
        .await
        .expect("launch")
        .summary
        .id;
    let _ = send(&threads, &thread_id, "first").await;
    let created = tokio::time::timeout(PATIENCE, async {
        while !started(&hold).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(created.is_ok(), "harness opening was not held");
    let second = send(&threads, &thread_id, "second").await;
    assert_eq!(second.status, TurnStatus::Queued);
    let subscription = threads.subscribe(thread_id.clone()).await.expect("observe");
    assert_eq!(
        subscription
            .detail
            .running_turn
            .as_ref()
            .map(|turn| turn.status),
        Some(TurnStatus::Running)
    );
    assert_eq!(subscription.detail.queued_turns.len(), 1);
    assert!(subscription.detail.pending_question.is_none());
    assert!(matches!(
        threads
            .answer_question(thread_id.clone(), RequestId::new(), QuestionAnswer::Decline,)
            .await,
        Err(ThreadsError::NoQuestion(_))
    ));
    assert_eq!(
        threads
            .wait(thread_id.clone(), Some(Duration::from_millis(50)))
            .await
            .expect("wait timeout"),
        WaitOutcome::Timeout
    );
    let third = send(&threads, &thread_id, "third").await;
    let cancelled = threads
        .cancel_queued(thread_id.clone(), third.id.clone())
        .await
        .expect("cancel queued");
    assert_eq!(cancelled.status, TurnStatus::Cancelled);
    threads.stop(thread_id.clone()).await.expect("stop");
    let outcome = wait_settled(&threads, &thread_id).await;
    let (status, answer, error) = completed(outcome);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(error, None);
    assert!(
        answer
            .as_deref()
            .is_some_and(|text| text.ends_with("</context>\n\nsecond")),
        "{answer:?}"
    );
    assert_eq!(
        turn_statuses(&store, &thread_id).await,
        [
            TurnStatus::Cancelled,
            TurnStatus::Completed,
            TurnStatus::Cancelled
        ]
    );
    let logged = prompt_log(&log);
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].ends_with("second"),
        "first prompt must never reach the harness: {logged:?}"
    );
}

#[tokio::test]
async fn subscribe_during_execution_replays_prefix_without_double_tail() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("subscribe-order").await;
    let mut early = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe early");
    let gate = sandbox.gate("mid");
    let _ = send(
        &sandbox.threads,
        &thread_id,
        &format!("partial-prose {}", gate.display()),
    )
    .await;
    let first_gate = sandbox.gate("mid-0");
    sandbox.wait_for(&started(&first_gate)).await;
    loop {
        if let Event::StreamDelta { chunk, .. } = next_event(&mut early).await
            && chunk.contains("before ")
        {
            break;
        }
    }
    drop(early);
    let mid = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe mid-flight");
    assert_eq!(
        mid.detail.running_turn.as_ref().map(|turn| turn.status),
        Some(TurnStatus::Running)
    );
    assert!(
        mid.page
            .entries
            .iter()
            .all(|entry| !matches!(entry.data, EntryData::Text { .. }))
    );
    let prefix = mid.prefix.as_ref().expect("in-flight block prefix");
    let (entry_id, prefix_chunk) = if let Event::StreamDelta {
        entry_id,
        kind: DeltaKind::Text,
        chunk,
        ..
    } = prefix
    {
        (entry_id.clone(), chunk.clone())
    } else {
        panic!("unexpected prefix {prefix:?}");
    };
    assert_eq!(prefix_chunk, "before ");
    let mut mid = mid;
    std::fs::write(&first_gate, "go").expect("release first hold");
    sandbox.wait_for(&sandbox.gate("mid-1.started")).await;
    let second_gate = sandbox.gate("mid-1");
    std::fs::write(&second_gate, "go").expect("release second hold");
    let expected = format!("before the crashecho: partial-prose {}", gate.display());
    let outcome = wait_settled(&sandbox.threads, &thread_id).await;
    let (_, answer, _) = completed(outcome);
    assert_eq!(answer.as_deref(), Some(expected.as_str()));
    let events = drain_events(&mut mid);
    let mut reconstructed = prefix_chunk;
    for event in &events {
        if let Event::StreamDelta {
            entry_id: id,
            kind: DeltaKind::Text,
            chunk,
            ..
        } = event
            && id == &entry_id
        {
            reconstructed.push_str(chunk);
        }
    }
    assert_eq!(reconstructed, expected);
    let durable = events
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::EntryUpserted { entry }
                    if entry.id == entry_id
                        && matches!(&entry.data, EntryData::Text { text } if text == &expected)
            )
        })
        .expect("durable entry event");
    let terminal = events
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::TurnUpserted(turn) if turn.status == TurnStatus::Completed
            )
        })
        .expect("terminal turn event");
    assert!(durable < terminal, "entry must precede terminal turn event");
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ThreadLive {
            state: ThreadLiveState::Idle,
            ..
        }
    )));
}

#[tokio::test]
async fn move_update_delete_conflicts_and_idle_owner_mutations() {
    let sandbox = Sandbox::open(&[]).await;
    let mut workspace_events = sandbox.threads.workspace_events();
    let thread_id = sandbox.launch("mutations").await;
    let gate = sandbox.gate("mutation-hold");
    let _first = send(
        &sandbox.threads,
        &thread_id,
        &format!("hold {}", gate.display()),
    )
    .await;
    sandbox.wait_for(&started(&gate)).await;
    let moved_cwd = sandbox.dir.path().join("moved");
    std::fs::create_dir(&moved_cwd).expect("create moved dir");
    assert!(matches!(
        sandbox
            .threads
            .update(
                thread_id.clone(),
                ThreadPatch {
                    model: Patch::Set("deep".to_owned()),
                    ..ThreadPatch::default()
                },
            )
            .await,
        Err(ThreadsError::Conflict(_))
    ));
    assert!(matches!(
        sandbox
            .threads
            .move_thread(
                thread_id.clone(),
                moved_cwd.to_string_lossy().into_owned(),
                moved_cwd.to_string_lossy().into_owned(),
            )
            .await,
        Err(ThreadsError::Conflict(_))
    ));
    assert!(matches!(
        sandbox.threads.delete_thread(thread_id.clone()).await,
        Err(ThreadsError::Conflict(_))
    ));
    let renamed = sandbox
        .threads
        .update(
            thread_id.clone(),
            ThreadPatch {
                title: Some("Renamed".to_owned()),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("harmless update while active");
    assert_eq!(renamed.summary.title, "Renamed");

    let queued_thread = sandbox.launch("queued").await;
    let queued = sandbox
        .store
        .enqueue_turn(
            queued_thread.clone(),
            Prompt {
                text: "queued".to_owned(),
                attachments: Vec::new(),
            },
            TurnOrigin::User,
            None,
        )
        .await
        .expect("enqueue queued");
    assert!(matches!(
        sandbox
            .threads
            .update(
                queued_thread.clone(),
                ThreadPatch {
                    model: Patch::Set("deep".to_owned()),
                    ..ThreadPatch::default()
                },
            )
            .await,
        Err(ThreadsError::Conflict(_))
    ));
    assert!(matches!(
        sandbox
            .threads
            .move_thread(
                queued_thread.clone(),
                moved_cwd.to_string_lossy().into_owned(),
                moved_cwd.to_string_lossy().into_owned(),
            )
            .await,
        Err(ThreadsError::Conflict(_))
    ));
    assert!(matches!(
        sandbox.threads.delete_thread(queued_thread.clone()).await,
        Err(ThreadsError::Conflict(_))
    ));
    let cancelled = sandbox
        .threads
        .cancel_queued(queued_thread.clone(), queued.id)
        .await
        .expect("cancel queued orphan");
    assert_eq!(cancelled.status, TurnStatus::Cancelled);

    std::fs::write(&gate, "go").expect("release hold");
    let _ = wait_settled(&sandbox.threads, &thread_id).await;

    let _ = send(&sandbox.threads, &thread_id, "remember old").await;
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    let old_session = sandbox
        .store
        .get_thread(thread_id.clone())
        .await
        .expect("get thread")
        .expect("thread")
        .session_id;
    let moved = sandbox
        .threads
        .move_thread(
            thread_id.clone(),
            moved_cwd.to_string_lossy().into_owned(),
            moved_cwd.to_string_lossy().into_owned(),
        )
        .await
        .expect("move idle thread");
    assert_eq!(moved.summary.cwd, moved_cwd.to_string_lossy());
    assert_eq!(moved.session_id, None);
    assert_ne!(moved.session_id, old_session);
    let _ = send(&sandbox.threads, &thread_id, "remember moved").await;
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    assert_eq!(
        std::fs::read_to_string(moved_cwd.join("MEMORY.md")).expect("new cwd memory"),
        "moved\n"
    );

    let subscription = sandbox
        .threads
        .subscribe(queued_thread.clone())
        .await
        .expect("subscribe before delete");
    assert!(
        sandbox
            .threads
            .delete_thread(queued_thread.clone())
            .await
            .expect("delete idle thread")
    );
    assert!(
        sandbox
            .store
            .get_thread(queued_thread.clone())
            .await
            .expect("get deleted thread")
            .is_none()
    );
    let mut subscription = subscription;
    let closed = tokio::time::timeout(PATIENCE, async {
        loop {
            match subscription.events.recv().await {
                Ok(_) => {}
                Err(broadcast::error::RecvError::Closed) => return true,
                Err(broadcast::error::RecvError::Lagged(_)) => return false,
            }
        }
    })
    .await
    .expect("subscription closes after delete");
    assert!(closed);
    assert!(matches!(
        sandbox.threads.delete_thread(queued_thread.clone()).await,
        Err(ThreadsError::Store(StoreError::NoThread(_)))
    ));
    assert!(matches!(
        sandbox
            .threads
            .update(
                queued_thread.clone(),
                ThreadPatch {
                    title: Some("missing".to_owned()),
                    ..ThreadPatch::default()
                },
            )
            .await,
        Err(ThreadsError::Store(StoreError::NoThread(_)))
    ));
    assert!(matches!(
        sandbox.threads.stop(queued_thread.clone()).await,
        Err(ThreadsError::Store(StoreError::NoThread(_)))
    ));
    let mut deleted_event = false;
    while let Ok(Ok(event)) =
        tokio::time::timeout(Duration::from_millis(200), workspace_events.recv()).await
    {
        if matches!(event, Event::ThreadDeleted { id } if id == queued_thread) {
            deleted_event = true;
            break;
        }
    }
    assert!(deleted_event);
}

#[tokio::test]
async fn concurrent_sends_and_queued_cancels_preserve_fifo() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("concurrent").await;
    let mut subscription = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe");
    let gate = sandbox.gate("concurrent-hold");
    let first = send(
        &sandbox.threads,
        &thread_id,
        &format!("hold {}", gate.display()),
    )
    .await;
    sandbox.wait_for(&started(&gate)).await;
    let (one, two, three) = tokio::join!(
        sandbox.threads.send(thread_id.clone(), user("one")),
        sandbox.threads.send(thread_id.clone(), user("two")),
        sandbox.threads.send(thread_id.clone(), user("three")),
    );
    let mut sent = [one.expect("one"), two.expect("two"), three.expect("three")];
    sent.sort_by_key(|turn| turn.seq);
    assert!(sent.iter().all(|turn| turn.status == TurnStatus::Queued));
    let (cancelled, fourth) = tokio::join!(
        sandbox
            .threads
            .cancel_queued(thread_id.clone(), sent[1].id.clone()),
        sandbox.threads.send(thread_id.clone(), user("fourth")),
    );
    let cancelled = cancelled.expect("cancel queued");
    assert_eq!(cancelled.status, TurnStatus::Cancelled);
    assert_eq!(cancelled.id, sent[1].id);
    let fourth = fourth.expect("fourth");
    assert_eq!(fourth.status, TurnStatus::Queued);
    let statuses = turn_statuses(&sandbox.store, &thread_id).await;
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == TurnStatus::Running)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == TurnStatus::Queued)
            .count(),
        3
    );
    std::fs::write(&gate, "go").expect("release hold");
    let (_, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(answer.as_deref(), Some("echo: fourth"));
    let turns = sandbox
        .store
        .list_turns(thread_id.clone())
        .await
        .expect("turns");
    let mut completed = Vec::new();
    for turn in &turns {
        if turn.id == first.id {
            continue;
        }
        if turn.id == sent[1].id {
            assert_eq!(turn.status, TurnStatus::Cancelled);
        } else {
            assert_eq!(turn.status, TurnStatus::Completed);
            completed.push(turn.seq);
        }
    }
    let mut sorted = completed.clone();
    sorted.sort_unstable();
    assert_eq!(completed, sorted, "completed turns run FIFO by seq");
    assert_eq!(completed.len(), 3);
    assert_eq!(
        turns
            .iter()
            .filter(|turn| turn.status == TurnStatus::Cancelled)
            .count(),
        1
    );
    let events = drain_events(&mut subscription);
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TurnUpserted(turn)
            if turn.id == sent[1].id && turn.status == TurnStatus::Cancelled
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TurnUpserted(turn) if turn.id == first.id && turn.status == TurnStatus::Running
    )));
}

#[tokio::test]
async fn cold_wait_after_trailing_queued_cancel_matches_warm_wait() {
    let sandbox = Sandbox::open(&[]).await;
    let empty = sandbox.launch("empty").await;
    assert_eq!(
        sandbox
            .threads
            .wait(empty.clone(), Some(Duration::from_millis(50)))
            .await
            .expect("wait empty"),
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: None,
            error: None,
        }
    );
    let thread_id = sandbox.launch("cold-wait").await;
    let gate = sandbox.gate("cold-wait-gate");
    let prompt = format!("hold {}", gate.display());
    let _first = send(&sandbox.threads, &thread_id, &prompt).await;
    sandbox.wait_for(&started(&gate)).await;
    let second = send(&sandbox.threads, &thread_id, "second").await;
    sandbox
        .threads
        .cancel_queued(thread_id.clone(), second.id)
        .await
        .expect("cancel trailing queued");
    std::fs::write(&gate, "go").expect("release hold");
    let warm = wait_settled(&sandbox.threads, &thread_id).await;
    assert_eq!(
        warm,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some(format!("echo: {prompt}")),
            error: None,
        }
    );
    let restarted = Threads::new(sandbox.store.clone(), config(&[]));
    let cold = restarted
        .wait(thread_id.clone(), Some(PATIENCE))
        .await
        .expect("cold wait");
    assert_eq!(cold, warm);
}

#[tokio::test]
async fn multi_block_final_answer_is_last_text_block_and_cold_wait_agrees() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("mixed").await;
    let _ = send(&sandbox.threads, &thread_id, "mixed").await;
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(error, None);
    assert_eq!(answer.as_deref(), Some("three"));
    let entries = sandbox
        .store
        .read_all_entries(thread_id.clone())
        .await
        .expect("entries");
    let text_blocks: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match &entry.data {
            EntryData::Text { text } => Some(text.as_str()),
            EntryData::Prompt { .. }
            | EntryData::Thought { .. }
            | EntryData::Tool(_)
            | EntryData::Error { .. }
            | EntryData::Compaction { .. }
            | EntryData::TaskResult { .. } => None,
        })
        .collect();
    assert_eq!(text_blocks, ["one two ", "three"]);
    let restarted = Threads::new(sandbox.store.clone(), config(&[]));
    assert_eq!(
        restarted
            .wait(thread_id, Some(PATIENCE))
            .await
            .expect("cold wait"),
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("three".to_owned()),
            error: None,
        }
    );
}

#[tokio::test]
async fn idle_expiry_drops_harness_and_resumes_stored_session() {
    let sandbox = Sandbox::open_config(&["ECHO_ACP_RESUME=load"], |config| {
        config.idle_timeout = Duration::from_millis(80);
    })
    .await;
    let thread_id = sandbox.launch("idle").await;
    let _ = send(&sandbox.threads, &thread_id, "session-id").await;
    let (_, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    let session = session_id(answer.as_deref().expect("session answer"));
    assert_eq!(
        sandbox
            .store
            .get_thread(thread_id.clone())
            .await
            .expect("get thread")
            .expect("thread")
            .session_id
            .as_deref(),
        Some(session.as_str())
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _ = send(&sandbox.threads, &thread_id, "restored-by").await;
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(error, None);
    assert_eq!(answer.as_deref(), Some("echo: restored=load"));
    assert_eq!(
        sandbox
            .store
            .get_thread(thread_id)
            .await
            .expect("get thread")
            .expect("thread")
            .session_id
            .as_deref(),
        Some(session.as_str())
    );
}

#[tokio::test]
async fn stop_ignoring_cancel_grace_terminates_turn_and_next_reopens() {
    let sandbox = Sandbox::open_config(&[], |config| {
        config.cancel_grace = Duration::from_millis(100);
    })
    .await;
    let thread_id = sandbox.launch("stubborn").await;
    let gate = sandbox.gate("stubborn");
    let _ = send(
        &sandbox.threads,
        &thread_id,
        &format!("stubborn {}", gate.display()),
    )
    .await;
    sandbox.wait_for(&started(&gate)).await;
    sandbox.threads.stop(thread_id.clone()).await.expect("stop");
    assert_eq!(
        wait_settled(&sandbox.threads, &thread_id).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Cancelled,
            answer: None,
            error: None,
        }
    );
    assert_eq!(
        turn_statuses(&sandbox.store, &thread_id).await,
        [TurnStatus::Cancelled]
    );
    let cancels = sandbox.gate("stubborn.cancels");
    assert!(cancels.exists(), "cancel notification was sent");
    let _ = send(&sandbox.threads, &thread_id, "works").await;
    let (status, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert!(answer.as_deref().is_some_and(|text| text.contains("works")));
}

#[tokio::test]
async fn seeds_exclude_thoughts_tools_and_current_turn() {
    let dir = TempDir::new().expect("temporary directory");
    let cwd = dir.path().join("work");
    std::fs::create_dir(&cwd).expect("create working directory");
    let log = dir.path().join("prompts.jsonl");
    let log_var = format!("ECHO_ACP_PROMPT_LOG={}", log.display());
    let store = Store::open(dir.path().join("viz.sqlite"))
        .await
        .expect("open store");
    let threads = Threads::new(store.clone(), config(&[&log_var]));
    let mut thread = NewThread::new(cwd.to_string_lossy(), cwd.to_string_lossy());
    thread.harness = Some("echo".to_owned());
    let thread_id = threads
        .launch(thread, None)
        .await
        .expect("launch")
        .summary
        .id;
    let _ = send(&threads, &thread_id, "mixed").await;
    let _ = wait_settled(&threads, &thread_id).await;
    let _ = threads
        .update(
            thread_id.clone(),
            ThreadPatch {
                model: Patch::Set("deep".to_owned()),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("switch model to force seed");
    let _ = send(&threads, &thread_id, "next").await;
    let _ = wait_settled(&threads, &thread_id).await;
    let logged = prompt_log(&log);
    let next = logged
        .iter()
        .find(|prompt| prompt.contains("</context>\n\nnext"))
        .expect("seeded prompt logged");
    let context = next
        .rsplit_once("</context>\n\n")
        .expect("context boundary")
        .0;
    assert!(context.contains("user: mixed"), "{context}");
    assert!(context.contains("assistant: one two "), "{context}");
    assert!(context.contains("assistant: three"), "{context}");
    assert!(!context.contains("hmm"), "thoughts excluded: {context}");
    assert!(
        !context.contains("never finishes"),
        "tool entries excluded: {context}"
    );
    assert!(
        !context.contains("user: next"),
        "current turn excluded: {context}"
    );
}

#[tokio::test]
async fn attachment_hydration_reaches_harness_prompt() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("attachments").await;
    let reference = sandbox
        .store
        .put_attachment(
            thread_id.clone(),
            &AttachmentInput {
                name: "pixel.png".to_owned(),
                mime: "image/png".to_owned(),
                data_base64: STANDARD.encode(b"not really png"),
            },
        )
        .await
        .expect("store attachment");
    sandbox
        .threads
        .send(
            thread_id.clone(),
            TurnInput {
                prompt: Prompt {
                    text: "inspect-prompt".to_owned(),
                    attachments: vec![reference],
                },
                origin: TurnOrigin::User,
                reply_to: None,
            },
        )
        .await
        .expect("send with attachment");
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(error, None);
    let answer = answer.expect("inspect answer");
    let payload = answer.strip_prefix("echo: ").expect("echo prefix");
    let parsed: Value = serde_json::from_str(payload).expect("inspect json");
    let blocks = parsed["blocks"].as_array().expect("blocks");
    assert!(blocks.iter().any(|block| {
        block["type"] == "image" && block["mimeType"] == "image/png" && block["hasData"] == true
    }));
    assert!(
        sandbox
            .store
            .read_all_entries(thread_id)
            .await
            .expect("entries")
            .iter()
            .any(|entry| matches!(
                &entry.data,
                EntryData::Prompt { attachments, .. } if attachments.len() == 1
            ))
    );
}

#[tokio::test]
async fn concurrent_wait_and_answer_do_not_block_each_other() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("concurrent-qa").await;
    let _ = send(&sandbox.threads, &thread_id, "ask").await;
    let question = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    let (wait_result, answer_result) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(
            sandbox.threads.wait(thread_id.clone(), None),
            sandbox.threads.answer_question(
                thread_id.clone(),
                question.id().clone(),
                QuestionAnswer::Accept {
                    fields: BTreeMap::from([("color".to_owned(), json!("blue"))]),
                },
            )
        )
    })
    .await
    .expect("concurrent wait and answer before timeout");
    answer_result.expect("answer");
    let outcome = wait_result.expect("wait");
    let outcome = if matches!(&outcome, WaitOutcome::WaitingQuestion { .. }) {
        wait_settled(&sandbox.threads, &thread_id).await
    } else {
        outcome
    };
    let (_, answer, _) = completed(outcome);
    assert_eq!(answer.as_deref(), Some("echo: color blue"));
}

#[tokio::test]
async fn durable_prompt_entry_failure_prevents_submission() {
    let dir = TempDir::new().expect("temporary directory");
    let cwd = dir.path().join("work");
    std::fs::create_dir(&cwd).expect("create working directory");
    let log = dir.path().join("prompts.jsonl");
    let log_var = format!("ECHO_ACP_PROMPT_LOG={}", log.display());
    let store = Store::open(dir.path().join("viz.sqlite"))
        .await
        .expect("open store");
    let threads = Threads::new(store.clone(), config(&[&log_var]));
    let mut thread = NewThread::new(cwd.to_string_lossy(), cwd.to_string_lossy());
    thread.harness = Some("echo".to_owned());
    let thread_id = threads
        .launch(thread, None)
        .await
        .expect("launch")
        .summary
        .id;
    let raw = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        dir.path().join("viz.sqlite").display()
    ))
    .await
    .expect("raw connection");
    sqlx::query(
        "CREATE TRIGGER deny_entries BEFORE INSERT ON entries
         BEGIN SELECT RAISE(FAIL, 'entry write denied'); END",
    )
    .execute(&raw)
    .await
    .expect("create denying trigger");
    raw.close().await;
    let _ = send(&threads, &thread_id, "must not submit").await;
    let (status, answer, error) = completed(wait_settled(&threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Failed);
    assert_eq!(answer, None);
    assert!(
        error
            .as_deref()
            .is_some_and(|message| message.contains("prompt entry")),
        "{error:?}"
    );
    assert!(prompt_log(&log).is_empty(), "prompt must not reach harness");
}

#[tokio::test]
async fn harness_title_and_options_are_retained_after_load() {
    let sandbox = Sandbox::open(&["ECHO_ACP_RESUME=load"]).await;
    let thread_id = sandbox
        .threads
        .launch(sandbox.thread(), None)
        .await
        .expect("launch")
        .summary
        .id;
    let _ = send(&sandbox.threads, &thread_id, "session-id").await;
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    let _ = send(&sandbox.threads, &thread_id, "crash").await;
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    let _ = send(&sandbox.threads, &thread_id, "restored-by").await;
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    let renamed = tokio::time::timeout(PATIENCE, async {
        loop {
            let stored = sandbox
                .store
                .get_thread(thread_id.clone())
                .await
                .expect("get thread")
                .expect("thread exists");
            if stored.summary.title == "live after load" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(renamed.is_ok(), "harness title was not applied");
    let subscription = sandbox
        .threads
        .subscribe(thread_id)
        .await
        .expect("subscribe");
    assert!(
        subscription
            .detail
            .available_options
            .iter()
            .any(|option| option.id == "model"),
        "options not retained: {:?}",
        subscription.detail.available_options
    );
    assert_eq!(subscription.detail.summary.title, "live after load");
}

#[tokio::test]
async fn durable_terminal_failure_reports_notice_halts_and_keeps_successor_queued() {
    let (finished_tx, mut finished_rx) = mpsc::unbounded_channel();
    let sandbox = Sandbox::open_config(&[], move |config| {
        config.finished = Some(finished_tx);
    })
    .await;
    let thread_id = sandbox.launch("terminal").await;
    let mut subscription = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe");
    let raw = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        sandbox.dir.path().join("viz.sqlite").display()
    ))
    .await
    .expect("raw connection");
    sqlx::query(
        "CREATE TRIGGER deny_finish BEFORE UPDATE OF status ON turns
         WHEN OLD.status = 'running'
         BEGIN SELECT RAISE(FAIL, 'terminal write denied'); END",
    )
    .execute(&raw)
    .await
    .expect("create denying trigger");
    raw.close().await;
    let gate = sandbox.gate("terminal-hold");
    let held_prompt = format!("hold {}", gate.display());
    let _ = send(&sandbox.threads, &thread_id, &held_prompt).await;
    sandbox.wait_for(&started(&gate)).await;
    let successor = send(&sandbox.threads, &thread_id, "successor").await;
    assert_eq!(successor.status, TurnStatus::Queued);
    std::fs::write(&gate, "go").expect("release held turn");
    let result = sandbox.threads.wait(thread_id.clone(), None).await;
    match result {
        Err(ThreadsError::Execution(message)) => {
            assert!(message.contains("finish turn"), "{message}");
        }
        Err(other) => panic!("expected execution failure, got {other:?}"),
        Ok(outcome) => panic!("expected execution failure, got {outcome:?}"),
    }
    assert!(
        finished_rx.try_recv().is_err(),
        "no terminal completion hook"
    );
    let turns = sandbox
        .store
        .list_turns(thread_id.clone())
        .await
        .expect("list turns");
    let first = turns
        .iter()
        .find(|turn| turn.id != successor.id)
        .expect("first turn");
    let queued = turns
        .iter()
        .find(|turn| turn.id == successor.id)
        .expect("successor turn");
    assert_eq!(
        first.status,
        TurnStatus::Running,
        "failed finish stays running"
    );
    assert_eq!(
        queued.status,
        TurnStatus::Queued,
        "advancement stops after terminal failure"
    );
    let mut events = Vec::new();
    loop {
        let event = next_event(&mut subscription).await;
        let notice = matches!(
            &event,
            Event::Notice {
                level: NoticeLevel::Error,
                message
            } if message.contains("finish turn")
        );
        events.push(event);
        if notice {
            break;
        }
    }
    assert!(
        events.iter().all(|event| !matches!(
            event,
            Event::TurnUpserted(turn)
                if turn.status != TurnStatus::Queued && turn.status != TurnStatus::Running
        )),
        "terminal turn event should not be emitted: {events:?}"
    );
    assert!(
        matches!(
            sandbox.threads.send(thread_id, user("later")).await,
            Err(ThreadsError::Execution(_))
        ),
        "halted actor rejects sends"
    );
}

#[tokio::test]
async fn permission_question_surfaces_and_answer_resolves() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("ask-permission").await;
    let mut subscription = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe");
    let _ = send(&sandbox.threads, &thread_id, "approve-choices").await;
    let question = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(question.message(), "Allow Fixture action?");
    let Question::Permission { options, .. } = &question else {
        panic!("expected a permission question");
    };
    assert!(
        options
            .iter()
            .any(|option| option.kind == PermissionKind::AllowOnce),
        "permission AllowOnce choice missing: {question:?}"
    );
    let events = drain_receiver(&mut subscription.events);
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::ThreadLive {
                state: ThreadLiveState::WaitingQuestion { question: live },
                ..
            } if live.id() == question.id()
        )),
        "WaitingQuestion live event missing: {events:?}"
    );
    let mid = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe mid-turn");
    assert_eq!(
        mid.detail
            .pending_question
            .as_ref()
            .map(|pending| pending.id().clone()),
        Some(question.id().clone())
    );
    sandbox
        .threads
        .answer_question(
            thread_id.clone(),
            question.id().clone(),
            permission_choice("allow"),
        )
        .await
        .expect("answer permission");
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(answer.as_deref(), Some("echo: outcome=allow"));
    assert_eq!(error, None);
}

#[tokio::test]
async fn permission_policy_allow_auto_answers_permission_but_not_form() {
    let sandbox = Sandbox::open_config(&[], |config| {
        config
            .harnesses
            .get_mut("echo")
            .expect("echo harness")
            .permissions = PermissionPolicy::Allow;
    })
    .await;
    let thread_id = sandbox.launch("allow-permission").await;
    let mut subscription = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe");
    let _ = send(&sandbox.threads, &thread_id, "approve-choices").await;
    let (status, answer, error) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(answer.as_deref(), Some("echo: outcome=allow"));
    assert_eq!(error, None);
    let events = drain_receiver(&mut subscription.events);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            Event::ThreadLive {
                state: ThreadLiveState::WaitingQuestion { .. },
                ..
            }
        )),
        "auto-answered permission question surfaced: {events:?}"
    );
    let detail = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe after allow")
        .detail;
    assert!(detail.pending_question.is_none());
    let _ = send(&sandbox.threads, &thread_id, "ask").await;
    let form = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(form.message(), "Which color?");
    sandbox
        .threads
        .answer_question(
            thread_id.clone(),
            form.id().clone(),
            QuestionAnswer::Accept {
                fields: BTreeMap::from([("color".to_owned(), Value::String("blue".to_owned()))]),
            },
        )
        .await
        .expect("answer form");
    let (status, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(answer.as_deref(), Some("echo: color blue"));
}

#[tokio::test]
async fn permission_policy_change_mid_thread_and_config_defaults() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("change-permission").await;
    let _ = send(&sandbox.threads, &thread_id, "approve-choices").await;
    let question = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(question.message(), "Allow Fixture action?");
    let before = sandbox
        .store
        .get_thread(thread_id.clone())
        .await
        .expect("get thread")
        .expect("thread exists");
    assert_eq!(before.permissions, PermissionPolicy::Ask);
    let updated = sandbox
        .threads
        .update(
            thread_id.clone(),
            ThreadPatch {
                permissions: Some(PermissionPolicy::Allow),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("allow policy");
    assert_eq!(updated.permissions, PermissionPolicy::Allow);
    assert_eq!(updated.session_id, before.session_id);
    let (status, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(answer.as_deref(), Some("echo: outcome=allow"));
    let detail = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe after policy change")
        .detail;
    assert!(detail.pending_question.is_none());
    let updated = sandbox
        .threads
        .update(
            thread_id.clone(),
            ThreadPatch {
                permissions: Some(PermissionPolicy::Ask),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("ask policy");
    assert_eq!(updated.permissions, PermissionPolicy::Ask);
    let _ = send(&sandbox.threads, &thread_id, "approve-choices").await;
    let question = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(question.message(), "Allow Fixture action?");
    sandbox
        .threads
        .answer_question(
            thread_id.clone(),
            question.id().clone(),
            permission_choice("allow"),
        )
        .await
        .expect("answer permission");
    let (status, answer, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(answer.as_deref(), Some("echo: outcome=allow"));

    let defaults = Sandbox::open_config(&[], |config| {
        config
            .bot_permissions
            .insert("helper".to_owned(), PermissionPolicy::Allow);
    })
    .await;
    let mut bot_thread = defaults.thread();
    bot_thread.bot = Some("helper".to_owned());
    let bot_stored = defaults
        .threads
        .launch(bot_thread, None)
        .await
        .expect("launch bot thread");
    assert_eq!(bot_stored.permissions, PermissionPolicy::Allow);
    let _ = send(&defaults.threads, &bot_stored.summary.id, "approve-choices").await;
    let (status, answer, _) =
        completed(wait_settled(&defaults.threads, &bot_stored.summary.id).await);
    assert_eq!(status, TurnOutcome::Completed);
    assert_eq!(answer.as_deref(), Some("echo: outcome=allow"));
    defaults
        .threads
        .delete_thread(bot_stored.summary.id.clone())
        .await
        .expect("delete bot thread");
    let mut explicit = defaults.thread();
    explicit.bot = Some("helper".to_owned());
    explicit.permissions = Some(PermissionPolicy::Ask);
    let explicit_stored = defaults
        .threads
        .launch(explicit, None)
        .await
        .expect("launch explicit thread");
    assert_eq!(explicit_stored.permissions, PermissionPolicy::Ask);
}

#[tokio::test]
async fn permission_question_is_withdrawn_on_stop() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("withdraw-permission").await;
    let _ = send(&sandbox.threads, &thread_id, "approve-choices").await;
    let question = waiting_question(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(question.message(), "Allow Fixture action?");
    sandbox
        .threads
        .stop(thread_id.clone())
        .await
        .expect("stop turn");
    let detail = sandbox
        .threads
        .subscribe(thread_id.clone())
        .await
        .expect("subscribe after stop")
        .detail;
    assert!(
        detail.pending_question.is_none(),
        "question was not withdrawn"
    );
    let (status, _, _) = completed(wait_settled(&sandbox.threads, &thread_id).await);
    assert_eq!(status, TurnOutcome::Cancelled);
}

struct CountGuard(Arc<AtomicUsize>);

impl Drop for CountGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl TypingGuard for CountGuard {}

struct CountTyping {
    created: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
}

impl TurnTyping for CountTyping {
    fn guard(&self, _thread: &ThreadId, _reply_to: &str) -> Option<Box<dyn TypingGuard>> {
        self.created.fetch_add(1, Ordering::Relaxed);
        Some(Box::new(CountGuard(Arc::clone(&self.dropped))))
    }
}

#[tokio::test]
async fn discord_turns_own_a_typing_guard_for_their_whole_run() {
    let sandbox = Sandbox::open(&[]).await;
    let thread_id = sandbox.launch("typing").await;
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    sandbox.threads.set_hooks(
        Some(Arc::new(CountTyping {
            created: Arc::clone(&created),
            dropped: Arc::clone(&dropped),
        })),
        None,
    );

    sandbox
        .threads
        .send(
            thread_id.clone(),
            TurnInput {
                prompt: Prompt {
                    text: "mixed".to_owned(),
                    attachments: Vec::new(),
                },
                origin: TurnOrigin::Discord,
                reply_to: Some("dm-channel".to_owned()),
            },
        )
        .await
        .expect("send discord turn");
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    assert_eq!(created.load(Ordering::Relaxed), 1);
    assert_eq!(dropped.load(Ordering::Relaxed), 1);

    send(&sandbox.threads, &thread_id, "mixed").await;
    let _ = wait_settled(&sandbox.threads, &thread_id).await;
    assert_eq!(created.load(Ordering::Relaxed), 1);
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
}
