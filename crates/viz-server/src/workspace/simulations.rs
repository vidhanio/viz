//! Deterministic barrier simulations for critical concurrency interleavings.
//!
//! Each scenario drives a real [`Workspace`] and SQLite database, ordering the
//! race with barriers and reservation gates rather than timing sleeps, and
//! asserts exact observable outcomes: prompts the harness actually received,
//! readable bytes, retained draft text, terminal outcomes, and the queued work
//! a restarted supervisor resumes.

#![expect(
    clippy::too_many_lines,
    reason = "multi-step deterministic concurrency simulations read top to bottom"
)]

mod fold;
mod machine;
mod output;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use tokio::sync::Barrier;
use viz_acp::FrozenPrompt;
use viz_protocol::{
    CancelDelivery, DeleteDraft, DeliveryCancelled, Draft, DraftId, DraftWritten, IdempotencyKey,
    LaunchIdentity, LaunchThread, Launched, OptionChange, OptionValue, Prompt, RunId, RunStatus,
    SaveDraft, SendInput, StopScope, StopThread, ThreadId, WaitEnd, WaitUntil, WorkspaceChange,
};

use super::{
    Change, StoredId, Work, Workspace, blobs,
    columns::StoredPrompt,
    delivery::{ClaimInput, Draft as ClaimDraft},
    reconcile,
    reservations::Gated,
    runs,
    segments::OpenSegment,
    threads,
};
use crate::{
    config::{Config, HarnessConfig},
    rpc::{CallCtx, Principal},
};

/// The file, under the simulation's directory, where the echo fixture logs
/// every prompt it receives.
const PROMPT_LOG: &str = "prompts.jsonl";

/// How long a simulation waits for the real harness to finish its runs.
const RUN_TIMEOUT: Duration = Duration::from_secs(30);

/// One prompt the echo fixture received.
#[derive(Debug, serde::Deserialize)]
struct Execution {
    /// The native session it arrived in.
    session: String,
    prompt: String,
}

struct Sim {
    dir: tempfile::TempDir,
    config: Config,
    ws: Arc<Workspace>,
}

impl Sim {
    async fn open() -> Self {
        Self::open_with(|_| BTreeMap::new()).await
    }

    /// A simulation whose default harness is the real echo fixture.
    async fn echo() -> Self {
        Self::open_with(|dir| Self::echo_harness(dir, &[])).await
    }

    /// A simulation whose default harness is the echo fixture speaking ACP
    /// v2.
    async fn echo_v2() -> Self {
        Self::open_with(|dir| Self::echo_harness(dir, &["--protocol=2"])).await
    }

    async fn open_with(harnesses: impl FnOnce(&Path) -> BTreeMap<String, HarnessConfig>) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = dir.path().join("state");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&cwd).expect("cwd");
        let harnesses = harnesses(dir.path());
        let default_harness = harnesses.keys().next().cloned();
        let config = Config {
            tailnet: None,
            environment: "test".to_owned(),
            cwd,
            state: viz_config::StateRoot::new(Some(state)).expect("state"),
            root: viz_config::ConfigRoot::resolve(Some(&dir.path().join("config.toml")))
                .expect("config root"),
            bots: Arc::default(),
            socket: viz_config::SocketPath::new(dir.path().join("viz.sock"))
                .expect("a socket path"),
            default_harness,
            harnesses,
            environments: BTreeMap::new(),
        };
        let (ws, _supervisor) = Workspace::open(&config, tokio::sync::mpsc::unbounded_channel().0)
            .await
            .expect("open workspace");
        Self { dir, config, ws }
    }

    /// Shuts the workspace down and opens it again from its database, as a
    /// server restart does. The returned supervisor runs once passed to
    /// [`Workspace::resume`], so recovered rows stay still until then.
    async fn restart(self) -> (Self, impl Future<Output = ()> + Send + 'static) {
        let Self { dir, config, ws } = self;
        ws.shutdown().await;
        // The state directory unlocks when the last holder lets go: the old
        // supervisor or a closing owner may still hold the workspace a
        // moment after shutdown, where a real restart's process exit would
        // have released it.
        let last = Arc::downgrade(&ws);
        drop(ws);
        tokio::time::timeout(Duration::from_secs(10), async {
            while last.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the workspace outlived its shutdown");
        let (ws, supervisor) = Workspace::open(&config, tokio::sync::mpsc::unbounded_channel().0)
            .await
            .expect("reopen workspace");
        (Self { dir, config, ws }, supervisor)
    }

    /// The real echo fixture as harness `echo`, the default, and again as
    /// `relay`, for switching harness. Both run with `flags` and log each
    /// prompt they receive under `dir`.
    fn echo_harness(dir: &Path, flags: &[&str]) -> BTreeMap<String, HarnessConfig> {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../viz/tests/fixtures/echo_acp.py");
        let log = dir.join(PROMPT_LOG);
        let log_secret = dir.join("prompt-log-path");
        fs::write(
            &log_secret,
            log.to_str().expect("the prompt log path is UTF-8"),
        )
        .expect("write the prompt log path secret");
        let log = viz_config::Secret::File { file: log_secret };
        let config = |name: &str| HarnessConfig {
            name: Some(name.to_owned()),
            command: "python3".to_owned(),
            args: std::iter::once(fixture.to_string_lossy().into_owned())
                .chain(flags.iter().map(|flag| (*flag).to_owned()))
                .collect(),
            env: BTreeMap::from([("ECHO_ACP_PROMPT_LOG".to_owned(), log.clone())]),
            model: Some("echo".to_owned()),
            effort: None,
        };
        BTreeMap::from([
            ("echo".to_owned(), config("Echo")),
            ("relay".to_owned(), config("Relay")),
        ])
    }

    /// Every prompt the harness has received, in order.
    fn executed(&self) -> Vec<String> {
        self.executions()
            .into_iter()
            .map(|execution| execution.prompt)
            .collect()
    }

    /// Every prompt the harness has received, in order, with its session.
    fn executions(&self) -> Vec<Execution> {
        match fs::read_to_string(self.dir.path().join(PROMPT_LOG)) {
            Ok(log) => log
                .lines()
                .map(|line| serde_json::from_str(line).expect("a logged prompt"))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("reading the prompt log: {error}"),
        }
    }

    /// Waits for `thread` to go idle under the real supervisor.
    async fn settle(&self, thread: ThreadId) {
        let waited = self
            .ws
            .wait_run(thread, None, WaitUntil::Done, RUN_TIMEOUT)
            .await
            .expect("wait for the thread");
        assert_eq!(waited.end, WaitEnd::Done, "thread {thread} did not settle");
    }

    /// Runs one pass of the production collector.
    fn collect(&self) -> tokio::task::JoinHandle<Result<(), crate::error::Error>> {
        let ws = Arc::clone(&self.ws);
        tokio::spawn(async move {
            reconcile::Collection {
                dir: &ws.dir,
                scratch: &ws.scratch,
                blobs: &ws.blobs,
                db: &ws.db,
                reservations: &ws.reservations,
            }
            .run()
            .await
        })
    }

    /// A scratch directory old enough for the collector to sweep.
    fn stale_scratch(&self, name: &str) -> PathBuf {
        let dir = self.ws.scratch.join(name);
        fs::create_dir_all(&dir).expect("create stale scratch");
        age_file(&dir);
        dir
    }

    /// Registers `dir` as a project named `name`.
    fn adopt(
        &self,
        dir: &Path,
        name: &str,
    ) -> tokio::task::JoinHandle<Result<crate::wire::Project, crate::error::Error>> {
        let ws = Arc::clone(&self.ws);
        let path = dir.to_string_lossy().into_owned();
        let name = name.to_owned();
        tokio::spawn(async move { ws.create_project(&path, Some(name)).await })
    }

    async fn seed_thread(&self, harness: &str, session: threads::SavedSession) -> ThreadId {
        let thread = ThreadId::new();
        let cwd = self.ws.cwd.to_string_lossy().into_owned();
        let harness = harness.to_owned();
        self.ws
            .db
            .write(move |mut tx| async move {
                let id = thread.stored();
                let now = super::now();
                sqlx::query!(
                    "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at)
                     VALUES (?1, 'sim', 0, ?2, ?3, ?4)",
                    id,
                    harness,
                    cwd,
                    now,
                )
                .execute(&mut *tx)
                .await?;
                tx.thread_created(thread, None, None);
                session.save(&mut tx, thread).await?;
                tx.commit(())
            })
            .await
            .expect("seed thread");
        thread
    }

    async fn seed_run(&self, thread: ThreadId, status: &str, text: &str) -> RunId {
        let run = RunId::new();
        let text = text.to_owned();
        let status = status.to_owned();
        self.ws
            .db
            .write(move |mut tx| async move {
                let run_key = run.stored();
                let thread_key = thread.stored();
                if status == "running" {
                    let segment = OpenSegment::current(&mut tx, thread).await?;
                    let segment_id = segment.stored();
                    let delivery = serde_json::json!({
                        "message": {
                            "turn": "ent_00000000-0000-0000-0000-000000000001",
                            "blocks": [{"type": "text", "text": text}],
                            "prompt": {"text": text, "refs": []},
                            "bot": null,
                            "reactions": [],
                        },
                        "replay": null,
                    })
                    .to_string();
                    let prompt = StoredPrompt::of(&Prompt::new(text))?;
                    sqlx::query!(
                        "INSERT INTO runs (id, thread, kind, status, prompt_json, prompt_entry,
                                          segment, delivery)
                         VALUES (?1, ?2, 'prompt', 'running', ?3, ?4, ?5, ?6)",
                        run_key,
                        thread_key,
                        prompt.json(),
                        [7_u8; 16].as_slice(),
                        segment_id,
                        delivery,
                    )
                    .execute(&mut *tx)
                    .await?;
                } else {
                    let prompt = StoredPrompt::of(&Prompt::new(text))?;
                    sqlx::query!(
                        "INSERT INTO runs (id, thread, kind, status, prompt_json)
                         VALUES (?1, ?2, 'prompt', ?3, ?4)",
                        run_key,
                        thread_key,
                        status,
                        prompt.json(),
                    )
                    .execute(&mut *tx)
                    .await?;
                }
                tx.dirty.run(thread);
                tx.commit(())
            })
            .await
            .expect("seed run");
        run
    }

    async fn running_attempt(&self, run: RunId) -> runs::BoundAttempt {
        self.ws
            .db
            .read(async move |db| runs::BoundAttempt::running(db, run).await)
            .await
            .expect("read attempt")
            .expect("running attempt")
    }

    async fn run_count(&self, thread: ThreadId) -> i64 {
        self.ws
            .db
            .read(async move |db| {
                let thread_key = thread.stored();
                Ok(
                    sqlx::query_scalar!("SELECT COUNT(*) FROM runs WHERE thread = ?1", thread_key,)
                        .fetch_one(&mut *db)
                        .await?,
                )
            })
            .await
            .expect("count runs")
    }

    async fn run_prompt(&self, run: RunId) -> Prompt {
        self.ws
            .db
            .read(async move |db| {
                let run_key = run.stored();
                let json =
                    sqlx::query_scalar!("SELECT prompt_json FROM runs WHERE id = ?1", run_key)
                        .fetch_one(&mut *db)
                        .await?;
                StoredPrompt::decode(&json)
            })
            .await
            .expect("read prompt")
    }
}

fn age_file(path: &Path) {
    let old = SystemTime::now() - Duration::from_hours(2);
    fs::File::open(path)
        .and_then(|file| file.set_modified(old))
        .expect("age path");
}

/// 1. Duplicate merged steering delivery before and after claim replays the
/// exact merged run, the harness executes it exactly once, and key reuse with
/// new text is refused.
#[tokio::test]
async fn merged_steering_delivery_before_and_after_claim() {
    let sim = Sim::echo().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let active = sim.seed_run(thread, "running", "active").await;
    let ctx = CallCtx::operator(Principal::Local);

    let key_a = IdempotencyKey::generate();
    let key_b = IdempotencyKey::generate();
    let send_a = SendInput {
        thread,
        prompt: Some(Prompt::new("part one")),
        request_id: Some(key_a.clone()),
    };
    let send_b = SendInput {
        thread,
        prompt: Some(Prompt::new("part two")),
        request_id: Some(key_b.clone()),
    };
    let run_a = sim.ws.send(&ctx, send_a.clone()).await.expect("send A").run;
    let run_b = sim.ws.send(&ctx, send_b.clone()).await.expect("send B").run;
    assert_eq!(run_a, run_b);

    // Concurrent replay of key B before claim using a deterministic barrier.
    let barrier = Arc::new(Barrier::new(2));
    let retry_before = {
        let ws = Arc::clone(&sim.ws);
        let req = send_b.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            ws.send(&CallCtx::operator(Principal::Local), req).await
        })
    };
    barrier.wait().await;
    let replayed = retry_before
        .await
        .expect("join")
        .expect("replay before claim");
    assert_eq!(replayed.run, run_a);
    assert_eq!(
        sim.run_count(thread).await,
        2,
        "only active + one merged run"
    );
    assert_eq!(sim.run_prompt(run_a).await.text, "part one\n\npart two");

    // Settle the active run, then restart so the real supervisor claims and
    // executes the merged run.
    sim.ws
        .db
        .write(move |mut tx| async move {
            let active_key = active.stored();
            sqlx::query!(
                "UPDATE runs SET status = 'cancelled' WHERE id = ?1",
                active_key
            )
            .execute(&mut *tx)
            .await?;
            tx.commit(())
        })
        .await
        .expect("finish active");
    let (sim, supervisor) = sim.restart().await;
    sim.ws.resume(supervisor);
    let finished = sim
        .ws
        .wait_run(thread, Some(run_a), WaitUntil::Done, RUN_TIMEOUT)
        .await
        .expect("wait for the merged run");
    assert_eq!(finished.end, WaitEnd::Done, "the merged run did not finish");
    assert_eq!(
        finished.run.map(|run| run.state.status()),
        Some(RunStatus::Completed)
    );

    // Replay both keys after the claim: still run A, and nothing executes.
    let after_b = sim
        .ws
        .send(&ctx, send_b)
        .await
        .expect("replay B after claim");
    assert_eq!(after_b.run, run_a);
    let after_a = sim
        .ws
        .send(&ctx, send_a)
        .await
        .expect("replay A after claim");
    assert_eq!(after_a.run, run_a);
    sim.settle(thread).await;
    assert_eq!(sim.run_count(thread).await, 2);
    assert_eq!(sim.executed(), ["part one\n\npart two"]);

    // Reusing key B with different content is refused.
    let mismatch = sim
        .ws
        .send(
            &ctx,
            SendInput {
                thread,
                prompt: Some(Prompt::new("mutated")),
                request_id: Some(key_b),
            },
        )
        .await;
    mismatch.expect_err("key reuse with different prompt must fail");
    sim.ws.shutdown().await;
}

/// 2. Stop racing delayed autosave and reconnect delete rejects stale
/// revisions and preserves the stopped prompt text verbatim.
#[tokio::test]
async fn stop_races_autosave_and_reconnect_without_losing_text() {
    let sim = Sim::open().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let _running = sim.seed_run(thread, "running", "active").await;
    let _pending = sim.seed_run(thread, "queued", "stopped steer").await;
    let draft_id = DraftId::for_thread(thread);

    let initial = sim
        .ws
        .save_draft(SaveDraft {
            draft: Draft {
                id: draft_id,
                prompt: Prompt::new("local note"),
                updated_at: 1,
            },
            expected_revision: None,
        })
        .await
        .expect("initial save")
        .value;
    let DraftWritten::Saved { revision: rev1 } = initial else {
        panic!("expected Saved, got {initial:?}");
    };

    // Deterministic barrier: stop commits, then stale autosave + stale delete
    // (as if delayed across reconnect) execute with `rev1`.
    let barrier = Arc::new(Barrier::new(2));
    let ws_stop = Arc::clone(&sim.ws);
    let stop_barrier = Arc::clone(&barrier);
    let stopper = tokio::spawn(async move {
        let stopped = ws_stop
            .stop(StopThread {
                thread,
                scope: StopScope::Turn,
            })
            .await
            .expect("stop");
        stop_barrier.wait().await;
        stopped
    });
    barrier.wait().await;
    stopper.await.expect("join stop");

    let after_stop = sim
        .ws
        .read_draft(draft_id)
        .await
        .expect("read draft")
        .expect("draft exists");
    assert_eq!(after_stop.prompt.text, "local note\n\nstopped steer");
    assert!(after_stop.revision > rev1);

    let stale_save = sim
        .ws
        .save_draft(SaveDraft {
            draft: Draft {
                id: draft_id,
                prompt: Prompt::new("stale autosave overwrite"),
                updated_at: 2,
            },
            expected_revision: Some(rev1),
        })
        .await
        .expect("stale save")
        .value;
    assert_eq!(
        stale_save,
        DraftWritten::Conflict {
            revision: Some(after_stop.revision)
        }
    );

    let stale_delete = sim
        .ws
        .delete_draft(DeleteDraft {
            draft: draft_id,
            expected_revision: rev1,
        })
        .await
        .expect("stale delete")
        .value;
    assert_eq!(
        stale_delete,
        DraftWritten::Conflict {
            revision: Some(after_stop.revision)
        }
    );

    let retained = sim
        .ws
        .read_draft(draft_id)
        .await
        .expect("read draft")
        .expect("draft preserved");
    assert_eq!(retained.prompt.text, "local note\n\nstopped steer");
    assert_eq!(retained.revision, after_stop.revision);
    sim.ws.shutdown().await;
}

/// 3. First-ever stop on a thread with no prior draft creates the canonical
/// `DraftId::for_thread` draft visible in directory snapshots and editable.
#[tokio::test]
async fn first_ever_stop_creates_visible_thread_draft() {
    let sim = Sim::open().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let draft_id = DraftId::for_thread(thread);
    assert!(sim.ws.read_draft(draft_id).await.expect("read").is_none());

    let _running = sim.seed_run(thread, "running", "active").await;
    let _pending = sim.seed_run(thread, "queued", "recover me").await;

    sim.ws
        .stop(StopThread {
            thread,
            scope: StopScope::All,
        })
        .await
        .expect("stop");

    let body = sim
        .ws
        .read_draft(draft_id)
        .await
        .expect("read draft")
        .expect("first-ever stop must create DraftId::for_thread");
    assert_eq!(body.prompt.text, "recover me");

    // Directory baseline exposes the exact same canonical DraftId for
    // composers.
    let baseline = sim.ws.snapshot().await.expect("snapshot");
    let summary = baseline.changes.iter().find_map(|change| match change {
        WorkspaceChange::DraftSummaryUpsert { draft } if draft.id == draft_id => Some(draft),
        WorkspaceChange::DraftSummaryUpsert { .. }
        | WorkspaceChange::ProjectUpsert { .. }
        | WorkspaceChange::ProjectRemoved { .. }
        | WorkspaceChange::ThreadUpsert { .. }
        | WorkspaceChange::ThreadRemoved { .. }
        | WorkspaceChange::ChildUpsert { .. }
        | WorkspaceChange::ChildRemoved { .. }
        | WorkspaceChange::DraftRemoved { .. }
        | WorkspaceChange::Resync => None,
    });
    let summary = summary.expect("draft summary visible in workspace snapshot");
    assert_eq!(summary.id, draft_id);
    assert_eq!(summary.revision, body.revision);

    // Subsequent edit at that revision succeeds and persists.
    let updated = sim
        .ws
        .save_draft(SaveDraft {
            draft: Draft {
                id: draft_id,
                prompt: Prompt::new("recover me edited"),
                updated_at: 10,
            },
            expected_revision: Some(body.revision),
        })
        .await
        .expect("save edit")
        .value;
    let DraftWritten::Saved { revision: rev2 } = updated else {
        panic!("expected Saved, got {updated:?}");
    };
    assert!(rev2 > body.revision);
    assert_eq!(
        sim.ws
            .read_draft(draft_id)
            .await
            .expect("reread")
            .expect("exists")
            .prompt
            .text,
        "recover me edited"
    );
    sim.ws.shutdown().await;
}

/// 4. The production collector, paused at the gate right after it reserves a
/// path, races a same-digest `PutBlob` and both orders of a project adopting
/// a stale scratch directory: no bytes are lost and no project points at a
/// deleted directory.
#[tokio::test]
async fn gc_races_same_digest_put_and_scratch_project_adoption() {
    let sim = Sim::open().await;
    let payload = b"barrier-verified blob bytes".to_vec();
    let info = sim
        .ws
        .put_blob(
            "note.txt".to_owned(),
            "text/plain".to_owned(),
            payload.clone(),
        )
        .await
        .expect("initial put");
    let digest = info.reference.blob.as_str().to_owned();
    let path = blobs::blob_path(sim.ws.blobs.root(), &info.reference.blob);

    // Age blob row and file past GC window.
    sim.ws
        .db
        .write(move |mut tx| async move {
            sqlx::query("UPDATE blobs SET created_at = 1")
                .execute(&mut *tx)
                .await?;
            tx.commit(())
        })
        .await
        .expect("age row");
    age_file(&path);

    // The collector owns the digest; the same-digest upload queues behind it,
    // and publishes only after the collector's delete and unlink.
    let mut gate = sim.ws.reservations.gate(path.clone());
    let collector = sim.collect();
    assert_eq!(gate.next().await, Gated::Granted);
    let putter = {
        let ws = Arc::clone(&sim.ws);
        let bytes = payload.clone();
        tokio::spawn(async move {
            ws.put_blob("note.txt".to_owned(), "text/plain".to_owned(), bytes)
                .await
        })
    };
    assert_eq!(gate.next().await, Gated::Queued);
    gate.open();
    collector.await.expect("join gc").expect("gc pass");
    let republished = putter.await.expect("join put").expect("republish succeeds");
    assert_eq!(republished.reference.blob.as_str(), digest);
    let (read_back, _, _) = sim
        .ws
        .read_blob_content(&republished.reference.blob, 1024)
        .await
        .expect("readable after GC race");
    assert_eq!(read_back, payload);

    // Branch watching settles a new project's checkout head.
    sim.ws.jobs.spawn(Arc::clone(&sim.ws).watch_branches());

    // The collector reserves a stale scratch directory first: the adoption
    // queues behind it and then finds the directory swept.
    let swept = sim.stale_scratch("swept-root");
    let mut gate = sim.ws.reservations.gate(swept.clone());
    let collector = sim.collect();
    assert_eq!(gate.next().await, Gated::Granted);
    let adoption = sim.adopt(&swept, "Swept");
    assert_eq!(gate.next().await, Gated::Queued);
    gate.open();
    collector.await.expect("join gc").expect("gc pass");
    adoption
        .await
        .expect("join adoption")
        .expect_err("adopting a swept directory fails");
    assert!(
        !swept.exists(),
        "the unreferenced scratch directory survived"
    );
    let projects = sim.ws.list_projects().await.expect("list projects");
    assert!(projects.projects.is_empty(), "a project lost its directory");

    // The adoption reserves the directory first: the collector skips it, and
    // once the project commits its reference keeps the directory.
    let adopted = sim.stale_scratch("adopted-root");
    let mut gate = sim.ws.reservations.gate(adopted.clone());
    let adoption = sim.adopt(&adopted, "Adopted");
    assert_eq!(gate.next().await, Gated::Granted);
    sim.collect().await.expect("join gc").expect("gc pass");
    assert!(adopted.is_dir(), "a reserved scratch directory was swept");
    gate.open();
    let project = adoption
        .await
        .expect("join adoption")
        .expect("adoption succeeds");
    sim.collect().await.expect("join gc").expect("gc pass");
    assert!(
        adopted.is_dir(),
        "collection removed an adopted project root"
    );
    assert_eq!(project.name, "Adopted");
    assert_eq!(Path::new(&project.path), adopted);
    sim.ws.shutdown().await;
}

/// 5. Clean restart settles crashed runs, preserves pending configuration, and
/// the restarted supervisor runs every queued input once, each thread's
/// continuation only after its configuration applies.
#[tokio::test]
async fn clean_restart_restores_pending_configuration_and_queued_runs() {
    let sim = Sim::echo().await;

    let pending_cfg = runs::Configuration {
        harness: None,
        changes: vec![OptionChange {
            option: "model".to_owned(),
            value: OptionValue::Select("deep".to_owned()),
        }],
    };
    let thread_a = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let thread_b = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let thread_c = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let thread_d = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let _run_b = sim.seed_run(thread_b, "queued", "first").await;
    let _run_c = sim.seed_run(thread_c, "queued", "second").await;
    let _run_d = sim.seed_run(thread_d, "queued", "third").await;
    let queued_cfg = pending_cfg.clone();
    sim.ws
        .db
        .write(move |mut tx| async move {
            queued_cfg.enqueue(&mut tx, thread_a, RunId::new()).await?;
            tx.commit(())
        })
        .await
        .expect("queue the pending configuration");
    let crashed_run = sim.seed_run(thread_a, "running", "crashed").await;

    let (sim, supervisor) = sim.restart().await;

    // 1. Crashed run settled as Interrupted.
    let crashed_status = sim
        .ws
        .db
        .read(async move |db| runs::status(db, thread_a, crashed_run).await)
        .await
        .expect("read status");
    assert_eq!(crashed_status, Some(RunStatus::Interrupted));

    // 2. The pending configuration on thread A survived restart.
    let pending = sim
        .ws
        .db
        .read(async move |db| runs::Configuration::pending(db, thread_a).await)
        .await
        .expect("pending configs");
    assert_eq!(pending, vec![pending_cfg]);

    // 3. The queue restored in strict FIFO order: older queued runs [B, C, D]
    // precede thread A's queued configuration and recovery continuation.
    let queued = sim
        .ws
        .db
        .read(async |db| threads::with_work(db).await)
        .await
        .expect("threads with work");
    assert_eq!(queued, vec![thread_b, thread_c, thread_d, thread_a]);

    // 4. The restarted supervisor runs the threads concurrently, each queued
    // input once, and A's priority-1 continuation precedes its configuration.
    sim.ws.resume(supervisor);
    for thread in [thread_a, thread_b, thread_c, thread_d] {
        sim.settle(thread).await;
    }
    let executed = sim.executed();
    assert_eq!(executed.len(), 4, "every queued run executed once");
    for prompt in ["first", "second", "third"] {
        assert_eq!(
            executed
                .iter()
                .filter(|executed| *executed == prompt)
                .count(),
            1,
            "{prompt:?} did not run exactly once: {executed:?}"
        );
    }
    let pending = sim
        .ws
        .db
        .read(async move |db| runs::Configuration::pending(db, thread_a).await)
        .await
        .expect("pending configs");
    assert!(
        pending.is_empty(),
        "the pending configuration never applied"
    );
    sim.ws.shutdown().await;
}

#[tokio::test]
async fn restart_applies_an_idle_harness_switch_without_input() {
    let sim = Sim::echo().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let configuration = runs::Configuration {
        harness: Some("relay".to_owned()),
        changes: Vec::new(),
    };
    sim.ws
        .db
        .write(move |mut tx| async move {
            configuration.enqueue(&mut tx, thread, RunId::new()).await?;
            tx.commit(())
        })
        .await
        .expect("commit switch without a supervisor");

    let (sim, supervisor) = sim.restart().await;
    let mut changes = sim.ws.subscribe();
    sim.ws.resume(supervisor);
    tokio::time::timeout(RUN_TIMEOUT, async {
        loop {
            let harness = sim
                .ws
                .db
                .read(async move |db| Ok(threads::StoredThread::require(db, thread).await?.harness))
                .await
                .expect("read harness");
            if harness == "relay" {
                break;
            }
            Change::next_touching(&mut changes, &[Work::Thread(thread)]).await;
        }
    })
    .await
    .expect("idle switch never applied");
    sim.ws.shutdown().await;
}

/// 6. Late remote delivery after cancel is fenced (execution count = 0), while
/// cancel after accepted delivery returns that exact delivery and stops it.
#[tokio::test]
async fn late_remote_delivery_after_cancel_is_fenced() {
    let sim = Sim::echo().await;
    let peer = CallCtx::peer(Principal::Peer(Arc::from("origin")));
    let parent = ThreadId::new();

    // Case A: cancel commits before late launch arrives.
    let fenced_child = ThreadId::new();
    let fenced_key = IdempotencyKey::generate();
    let barrier = Arc::new(Barrier::new(2));
    let cancel_task = {
        let ws = Arc::clone(&sim.ws);
        let peer = peer.clone();
        let key = fenced_key.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            let decision = ws
                .cancel_delivery(
                    &peer,
                    CancelDelivery {
                        thread: fenced_child,
                        request_id: key,
                    },
                )
                .await
                .expect("cancel delivery");
            barrier.wait().await;
            decision
        })
    };
    barrier.wait().await;
    assert_eq!(cancel_task.await.expect("join"), DeliveryCancelled::Fenced);
    let late = sim
        .ws
        .launch(
            peer.clone(),
            LaunchThread {
                identity: LaunchIdentity::Preallocated {
                    child: fenced_child,
                    parent,
                    request_id: fenced_key,
                },
                title: Some("late".to_owned()),
                prompt: Some(Prompt::new("must not run")),
                ..LaunchThread::default()
            },
        )
        .await;
    late.expect_err("late launch after fence must be rejected");
    assert_eq!(sim.run_count(fenced_child).await, 0);

    // Case B: launch commits before cancel arrives.
    let accepted_child = ThreadId::new();
    let accepted_key = IdempotencyKey::generate();
    let launched = sim
        .ws
        .launch(
            peer.clone(),
            LaunchThread {
                identity: LaunchIdentity::Preallocated {
                    child: accepted_child,
                    parent,
                    request_id: accepted_key.clone(),
                },
                title: Some("accepted".to_owned()),
                prompt: Some(Prompt::new("already accepted")),
                ..LaunchThread::default()
            },
        )
        .await
        .expect("launch commits");
    let run = launched.run.expect("launch created a run");

    let decision = sim
        .ws
        .cancel_delivery(
            &peer,
            CancelDelivery {
                thread: accepted_child,
                request_id: accepted_key.clone(),
            },
        )
        .await
        .expect("cancel accepted delivery");
    assert_eq!(
        decision,
        DeliveryCancelled::Accepted {
            launched: Launched {
                thread: accepted_child,
                run: Some(run),
            },
        }
    );
    // Retrying cancel repeats the exact same decision.
    let retry = sim
        .ws
        .cancel_delivery(
            &peer,
            CancelDelivery {
                thread: accepted_child,
                request_id: accepted_key,
            },
        )
        .await
        .expect("retry cancel");
    assert_eq!(retry, decision);
    assert_eq!(
        sim.ws
            .db
            .read(async move |db| runs::status(db, accepted_child, run).await)
            .await
            .expect("status"),
        Some(RunStatus::Cancelled)
    );
    sim.ws.shutdown().await;
}

/// A session open the thread asked for, committed while no supervisor ran,
/// is found by the restarted supervisor's scan with no notification to
/// deliver it. The task clears the request only once the open has run, and
/// the open recorded no setup failure.
#[tokio::test]
async fn a_requested_open_survives_a_restart() {
    let sim = Sim::echo().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    sim.ws.retry_setup(thread).await.expect("request an open");
    let (sim, supervisor) = sim.restart().await;
    let mut changes = sim.ws.subscribe();
    sim.ws.resume(supervisor);
    let opened = async {
        loop {
            let (requested, failure) = sim
                .ws
                .db
                .read(async move |db| {
                    let thread_key = thread.stored();
                    let failure = sqlx::query_scalar!(
                        "SELECT setup_failure_detail FROM threads WHERE id = ?1",
                        thread_key
                    )
                    .fetch_one(&mut *db)
                    .await?;
                    let requested = sqlx::query_scalar!(
                        "SELECT EXISTS (
                             SELECT 1 FROM runs
                             WHERE thread = ?1 AND kind = 'open'
                               AND status IN ('queued', 'running')
                         ) != 0",
                        thread_key,
                    )
                    .fetch_one(&mut *db)
                    .await?;
                    Ok((requested != 0, failure))
                })
                .await
                .expect("read the thread");
            if !requested {
                return failure;
            }
            Change::next_touching(&mut changes, &[Work::Thread(thread)]).await;
        }
    };
    let failure = tokio::time::timeout(RUN_TIMEOUT, opened)
        .await
        .expect("the requested open ran after the restart");
    assert_eq!(failure, None, "the requested open failed");
    sim.ws.shutdown().await;
}

/// A prompt a v2 harness accepted is in its session: the restart that cut it
/// short continues it without resending it, where an unconfirmed prompt is
/// resent under its key (`a_crashed_v2_prompt_is_retried_under_its_key_
/// without_running_twice` in the ACP smoke tests).
#[tokio::test]
async fn an_accepted_v2_prompt_continues_without_a_resend() {
    let sim = Sim::echo_v2().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let (sim, supervisor) = sim.restart().await;
    sim.ws.resume(supervisor);
    let ctx = CallCtx::operator(Principal::Local);
    let send = |text: String| SendInput {
        thread,
        prompt: Some(Prompt::new(text)),
        request_id: Some(IdempotencyKey::generate()),
    };
    // The first prompt makes the session one the harness has saved.
    sim.ws
        .send(&ctx, send("hello".to_owned()))
        .await
        .expect("send hello");
    sim.settle(thread).await;
    let held = format!("hold {}", sim.dir.path().join("release").display());
    let run = sim
        .ws
        .send(&ctx, send(held.clone()))
        .await
        .expect("send")
        .run;
    // Acceptance is bookkeeping no projection shows and no owner acts on,
    // so it publishes nothing to wait for.
    let accepted = async {
        loop {
            let accepted = sim
                .ws
                .db
                .read(async move |db| {
                    let run_key = run.stored();
                    Ok(sqlx::query_scalar!(
                        "SELECT accepted_message IS NOT NULL AS \"accepted!: bool\"
                         FROM runs WHERE id = ?1",
                        run_key
                    )
                    .fetch_one(&mut *db)
                    .await?)
                })
                .await
                .expect("read the run");
            if accepted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(RUN_TIMEOUT, accepted)
        .await
        .expect("the harness accepted the held prompt");

    let (sim, supervisor) = sim.restart().await;
    let retries = sim
        .ws
        .db
        .read(async move |db| {
            let thread_key = thread.stored();
            Ok(sqlx::query_scalar!(
                "SELECT retries FROM runs WHERE thread = ?1 AND kind = 'resume'",
                thread_key
            )
            .fetch_one(&mut *db)
            .await?)
        })
        .await
        .expect("read the resume");
    assert_eq!(retries, None, "the resume retries an accepted prompt");
    sim.ws.resume(supervisor);
    sim.settle(thread).await;
    let log = |name: &str| -> Vec<String> {
        match fs::read_to_string(sim.config.cwd.join(format!(".echo-acp-v2-{name}"))) {
            Ok(log) => log
                .lines()
                .map(|line| serde_json::from_str(line).expect("a logged prompt"))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("reading the {name} log: {error}"),
        }
    };
    assert_eq!(
        log("deduplicated"),
        Vec::<String>::new(),
        "the prompt was resent"
    );
    assert_eq!(
        log("executed"),
        ["hello".to_owned(), held, runs::RESUME_PROMPT.to_owned()],
        "the harness ran the accepted prompt again"
    );
    sim.ws.shutdown().await;
}

#[tokio::test]
async fn recovery_stops_after_three_silent_interruptions() {
    use viz_protocol::{Body, EntryAnchor, EntryData, Segment, TranscriptEntry};

    use super::transcript::PreparedEntry;

    let mut sim = Sim::echo().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    sim.seed_run(thread, "queued", "original").await;

    // Claim each queued continuation without letting the harness finish it.
    // Output on the third attempt buys another three silent attempts.
    for attempt in 1..=6 {
        let (_, head) = sim
            .ws
            .db
            .read(async move |db| runs::next(db, thread).await)
            .await
            .expect("read queue");
        let runs::Head::Prompt(head) = head.expect("work queued") else {
            panic!("a prompt run was expected at the head");
        };
        let head = head.stage(&sim.ws.blobs).await.expect("stage");
        if attempt > 1 {
            assert_eq!(head.prompt(), &Prompt::new(runs::RESUME_PROMPT));
        }
        let claimed = sim
            .ws
            .db
            .write(move |mut tx| async move {
                let segment = OpenSegment::current(&mut tx, thread).await?;
                let value = head
                    .claim(
                        &mut tx,
                        thread,
                        segment,
                        ClaimInput {
                            briefing: None,
                            draft: ClaimDraft {
                                instructions: None,
                                message: FrozenPrompt::default(),
                            },
                        },
                    )
                    .await?;
                tx.commit(value)
            })
            .await
            .expect("start")
            .expect("claimed");
        drop(claimed);
        if attempt == 3 {
            sim.ws
                .db
                .write(move |mut tx| async move {
                    PreparedEntry::inline(&EntryData::Transcript(TranscriptEntry {
                        key: "answer".into(),
                        order: 0,
                        body: Body::Text(Segment {
                            text: "partial answer".into(),
                            message: "answer".into(),
                            started_at: None,
                            ended_at: None,
                        }),
                    }))?
                    .insert(&mut tx, thread, None)
                    .await?;
                    tx.commit(())
                })
                .await
                .expect("commit progress");
        }
        sim = sim.restart().await.0;
    }
    assert_eq!(sim.run_count(thread).await, 6, "no seventh attempt");
    let page = sim
        .ws
        .entries(thread, EntryAnchor::Latest, 1)
        .await
        .expect("read last entry");
    assert!(matches!(&page.entries.last().expect("settlement").data,
        EntryData::Run(end) if end.error.as_deref().is_some_and(|error| error.contains("3 interruptions without progress"))));

    let (sim, supervisor) = sim.restart().await;
    sim.ws.resume(supervisor);
    sim.ws
        .send(
            &CallCtx::operator(Principal::Local),
            SendInput {
                thread,
                prompt: Some(Prompt::new("try again")),
                request_id: Some(IdempotencyKey::generate()),
            },
        )
        .await
        .expect("send new input");
    sim.settle(thread).await;
    assert!(matches!(sim.executed().as_slice(), [prompt] if prompt.ends_with("try again")));
}

fn placement_project(sim: &Sim) -> PathBuf {
    let repo = sim.dir.path().join("placement-project");
    fs::create_dir(&repo).expect("project");
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Sim",
            "-c",
            "user.email=sim@example.org",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()
                .expect("git")
                .success()
        );
    }
    repo
}

#[tokio::test]
async fn interrupted_placement_retries_with_one_checkout() {
    let sim = Sim::echo().await;
    let repo = placement_project(&sim);
    let project = repo.to_str().expect("project path");
    let thread = ThreadId::new();
    let target = viz_protocol::WorktreeTarget::New {
        base: None,
        branch: None,
    };
    let first = sim
        .ws
        .place(
            super::git::PlacementOwner {
                thread,
                title: "retry",
            },
            project,
            &repo,
            &target,
        )
        .await
        .expect("create checkout");
    let checkout = first.checkout.clone();
    drop(first);
    let (sim, _) = sim.restart().await;
    assert_eq!(
        super::git::list(&repo).await.expect("after restart").len(),
        1
    );
    let registered = project.to_owned();
    sim.ws
        .db
        .write(move |mut tx| async move {
            super::projects::StoredProject::insert(&mut tx, &registered, "demo").await?;
            tx.commit(())
        })
        .await
        .expect("register");
    let request = LaunchThread {
        identity: LaunchIdentity::Preallocated {
            child: thread,
            parent: ThreadId::new(),
            request_id: IdempotencyKey::generate(),
        },
        title: Some("retry".to_owned()),
        placement: viz_protocol::Placement::Existing(project.to_owned()),
        worktree: Some(target),
        ..LaunchThread::default()
    };
    let peer = CallCtx::peer(Principal::Peer(Arc::from("origin")));
    let launched = sim
        .ws
        .launch(peer.clone(), request.clone())
        .await
        .expect("retry");
    assert_eq!(launched.thread, thread);
    let (sim, _) = sim.restart().await;
    let replay = sim.ws.launch(peer, request).await.expect("replay");
    assert_eq!(replay.thread, thread);
    let entries = super::git::list(&repo).await.expect("after replay");
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| Some(&entry.path) == checkout.worktree.as_ref())
    );
}

#[tokio::test]
async fn interrupted_delete_finishes_once() {
    enum Cut {
        Committed,
        DirectoryRemoved,
        WorktreeRemoved,
        BranchRemoved,
    }

    for cut in [
        Cut::Committed,
        Cut::DirectoryRemoved,
        Cut::WorktreeRemoved,
        Cut::BranchRemoved,
    ] {
        let sim = Sim::echo().await;
        let repo = placement_project(&sim);
        let project = repo.to_str().expect("project path").to_owned();
        let registered = project.clone();
        sim.ws
            .db
            .write(move |mut tx| async move {
                super::projects::StoredProject::insert(&mut tx, &registered, "demo").await?;
                tx.commit(())
            })
            .await
            .expect("register");
        let (sim, supervisor) = sim.restart().await;
        sim.ws.resume(supervisor);
        let thread = sim
            .ws
            .launch(
                CallCtx::peer(Principal::Peer(Arc::from("origin"))),
                LaunchThread {
                    title: Some("remove".to_owned()),
                    placement: viz_protocol::Placement::Existing(project),
                    worktree: Some(viz_protocol::WorktreeTarget::New {
                        base: None,
                        branch: None,
                    }),
                    ..LaunchThread::default()
                },
            )
            .await
            .expect("launch")
            .thread;
        let checkout = super::git::list(&repo)
            .await
            .expect("list")
            .into_iter()
            .find(|entry| !entry.main)
            .expect("checkout");
        let branch = checkout.branch.expect("branch");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .expect("git");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        // Stop Git at the commit boundary, then advance to each crash point.
        git(&["worktree", "lock", &checkout.path]);
        assert!(matches!(
            sim.ws.delete(thread, true).await.expect("delete"),
            viz_protocol::ThreadDeleted::RemovalFailed { .. }
        ));
        git(&["worktree", "unlock", &checkout.path]);
        match cut {
            Cut::Committed => {}
            Cut::DirectoryRemoved => fs::remove_dir_all(&checkout.path).expect("remove directory"),
            Cut::WorktreeRemoved | Cut::BranchRemoved => {
                git(&["worktree", "remove", &checkout.path]);
                if matches!(cut, Cut::BranchRemoved) {
                    git(&["branch", "-D", &branch]);
                }
            }
        }
        let (sim, _) = sim.restart().await;
        assert!(!Path::new(&checkout.path).exists());
        assert_eq!(super::git::list(&repo).await.expect("recovered").len(), 1);
        assert_eq!(git(&["branch", "--list", &branch]), Vec::<u8>::new());
        sim.ws
            .db
            .read(async move |db| {
                let key = thread.stored();
                assert!(
                    sqlx::query!("SELECT id FROM threads WHERE id = ?", key)
                        .fetch_optional(&mut *db)
                        .await?
                        .is_none()
                );
                assert!(
                    sqlx::query!("SELECT thread FROM unbound_checkouts WHERE thread = ?", key)
                        .fetch_optional(db)
                        .await?
                        .is_none()
                );
                Ok(())
            })
            .await
            .expect("settled");
        git(&["branch", &branch]);
        let (_sim, _) = sim.restart().await;
        assert_ne!(git(&["branch", "--list", &branch]), Vec::<u8>::new());
    }
}
