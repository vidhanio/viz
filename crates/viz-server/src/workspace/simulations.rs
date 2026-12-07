//! Deterministic barrier simulations for critical concurrency interleavings.
//!
//! Each scenario drives a real [`Workspace`] and SQLite database using
//! `tokio::sync::Barrier` synchronization (no timing sleeps) and asserts exact
//! observable outcomes: prompt content, execution count, readable bytes,
//! retained draft text, terminal outcomes, FIFO quota order, and replica
//! equality with a fresh snapshot.

#![expect(
    clippy::too_many_lines,
    reason = "multi-step deterministic concurrency simulations read top to bottom"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use tokio::sync::{Barrier, broadcast};
use viz_protocol::{
    CancelDelivery, DeleteDraft, DeliveryCancelled, Draft, DraftId, DraftTarget, DraftWritten,
    IdempotencyKey, LaunchThread, Launched, OptionChange, OptionValue, Prompt, RunId, RunStatus,
    SaveDraft, SendInput, StopScope, StopThread, ThreadId, WorkspaceChange,
};

use super::{
    Change, StoredId, Workspace, blobs,
    broadcast::BROADCAST_CAPACITY,
    capacity::{Capacity, Decision},
    reconcile, runs, threads,
    transcript::PreparedEntry,
};
use crate::{
    config::{Config, HarnessConfig},
    rpc::{CallCtx, Principal},
};

struct Sim {
    _dir: tempfile::TempDir,
    config: Config,
    ws: Arc<Workspace>,
}

impl Sim {
    async fn open() -> Self {
        Self::open_with_quota(BTreeMap::new(), BTreeMap::new()).await
    }

    async fn open_with_quota(
        harnesses: BTreeMap<String, HarnessConfig>,
        quota_groups: BTreeMap<String, i64>,
    ) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = dir.path().join("state");
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&cwd).expect("cwd");
        let default_harness = harnesses.keys().next().cloned();
        let config = Config {
            environment: "test".to_owned(),
            cwd,
            state_dir: state,
            socket: dir.path().join("viz.sock"),
            default_harness,
            harnesses,
            environments: BTreeMap::new(),
            quota_groups,
        };
        let (ws, _supervisor) = Workspace::open(&config).await.expect("open workspace");
        Self {
            _dir: dir,
            config,
            ws,
        }
    }

    async fn restart(self) -> Self {
        let Self {
            _dir: dir,
            config,
            ws,
        } = self;
        ws.shutdown().await;
        drop(ws);
        let (ws, _supervisor) = Workspace::open(&config).await.expect("reopen workspace");
        Self {
            _dir: dir,
            config,
            ws,
        }
    }

    async fn seed_thread(&self, harness: &str, session: threads::SavedSession) -> ThreadId {
        let thread = ThreadId::new();
        let cwd = self.ws.cwd.to_string_lossy().into_owned();
        let session_json = super::json(&session).expect("encode session");
        let harness = harness.to_owned();
        self.ws
            .db
            .write(async move |tx| {
                let id = thread.stored();
                let now = super::now();
                sqlx::query!(
                    "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, session)
                     VALUES (?1, 'sim', 0, ?2, ?3, ?4, ?5)",
                    id,
                    harness,
                    cwd,
                    now,
                    session_json,
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
            .expect("seed thread");
        thread
    }

    async fn seed_run(&self, thread: ThreadId, status: &str, text: &str) -> RunId {
        let run = RunId::new();
        let prompt = super::json(&Prompt::new(text)).expect("encode prompt");
        let status = status.to_owned();
        self.ws
            .db
            .write(async move |tx| {
                let run_key = run.stored();
                let thread_key = thread.stored();
                sqlx::query!(
                    "INSERT INTO runs (id, thread, kind, status, prompt)
                     VALUES (?1, ?2, 'prompt', ?3, ?4)",
                    run_key,
                    thread_key,
                    status,
                    prompt,
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
            .expect("seed run");
        run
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
        let raw = self
            .ws
            .db
            .read(async move |db| {
                let run_key = run.stored();
                Ok(
                    sqlx::query_scalar!("SELECT prompt FROM runs WHERE id = ?1", run_key)
                        .fetch_one(&mut *db)
                        .await?,
                )
            })
            .await
            .expect("read prompt");
        super::from_json(&raw).expect("decode prompt")
    }

    async fn claim_head(&self, thread: ThreadId) -> runs::Claimed {
        let (_, head) = self
            .ws
            .db
            .read(async move |db| runs::next(db, thread).await)
            .await
            .expect("next");
        let head = head.expect("head exists");
        let staged = head
            .start_entry()
            .map(PreparedEntry::inline)
            .transpose()
            .expect("stage start");
        self.ws
            .db
            .write(async move |tx| head.start(tx, thread, staged.as_ref()).await)
            .await
            .expect("claim write")
            .expect("claimed head")
    }
}

fn age_file(path: &Path) {
    let old = SystemTime::now() - Duration::from_hours(2);
    fs::File::open(path)
        .and_then(|file| file.set_modified(old))
        .expect("age path");
}

fn echo_harness() -> BTreeMap<String, HarnessConfig> {
    let mut quota_models = BTreeMap::new();
    quota_models.insert("m1".to_owned(), "gpu".to_owned());
    let mut harnesses = BTreeMap::new();
    harnesses.insert(
        "echo".to_owned(),
        HarnessConfig {
            name: Some("Echo".to_owned()),
            command: "echo".to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
            model: Some("m1".to_owned()),
            effort: None,
            quota_group: None,
            quota_models,
        },
    );
    harnesses
}

/// 1. Duplicate merged steering delivery before and after claim replays the
/// exact merged run, never appends twice, and refuses key reuse with new text.
#[tokio::test]
async fn merged_steering_delivery_before_and_after_claim() {
    let sim = Sim::open().await;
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
    let run_a = sim.ws.send(&ctx, send_a).await.expect("send A").run;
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

    // Settle active run and claim the merged steering run once.
    sim.ws
        .db
        .write(async move |tx| {
            let active_key = active.stored();
            sqlx::query!(
                "UPDATE runs SET status = 'cancelled' WHERE id = ?1",
                active_key
            )
            .execute(&mut **tx)
            .await?;
            Ok(())
        })
        .await
        .expect("finish active");
    let claimed = sim.claim_head(thread).await;
    assert_eq!(claimed.id, run_a);
    assert_eq!(claimed.prompt.text, "part one\n\npart two");

    // Replay both keys AFTER claim: still returns run_a, zero extra runs.
    let after_b = sim
        .ws
        .send(&ctx, send_b)
        .await
        .expect("replay B after claim");
    assert_eq!(after_b.run, run_a);
    let after_a = sim
        .ws
        .send(
            &ctx,
            SendInput {
                thread,
                prompt: Some(Prompt::new("part one")),
                request_id: Some(key_a),
            },
        )
        .await
        .expect("replay A after claim");
    assert_eq!(after_a.run, run_a);
    assert_eq!(sim.run_count(thread).await, 2, "execution count stays 1");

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
                target: DraftTarget::Thread { thread },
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
                target: DraftTarget::Thread { thread },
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
    assert_eq!(summary.target, DraftTarget::Thread { thread });
    assert_eq!(summary.revision, body.revision);

    // Subsequent edit at that revision succeeds and persists.
    let updated = sim
        .ws
        .save_draft(SaveDraft {
            draft: Draft {
                id: draft_id,
                target: DraftTarget::Thread { thread },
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

/// 4. Blob GC racing same-digest `PutBlob` and scratch GC racing project root
/// adoption both synchronize via reservations without data loss.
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
    let path = blobs::blob_path(sim.ws.blobs.root(), &digest).expect("blob path");

    // Age blob row and file past GC window.
    sim.ws
        .db
        .write(async |tx| {
            sqlx::query("UPDATE blobs SET created_at = 1")
                .execute(&mut **tx)
                .await?;
            Ok(())
        })
        .await
        .expect("age row");
    age_file(&path);

    // Hold the digest reservation as GC does; synchronize put_blob via Barrier.
    let gc_guard = sim
        .ws
        .reservations
        .try_acquire(path.clone())
        .await
        .expect("gc acquires digest");
    let entered = Arc::new(Barrier::new(2));
    let putter = {
        let ws = Arc::clone(&sim.ws);
        let bytes = payload.clone();
        let entered = Arc::clone(&entered);
        tokio::spawn(async move {
            entered.wait().await;
            ws.put_blob("note.txt".to_owned(), "text/plain".to_owned(), bytes)
                .await
        })
    };
    entered.wait().await;
    // Simulate GC deleting the aged row & unlinking while holding the guard.
    sim.ws
        .db
        .write(async move |tx| {
            sqlx::query("DELETE FROM blobs").execute(&mut **tx).await?;
            Ok(())
        })
        .await
        .expect("gc delete");
    fs::remove_file(&path).expect("gc unlink");
    drop(gc_guard);

    let republished = putter.await.expect("join put").expect("republish succeeds");
    assert_eq!(republished.reference.blob.as_str(), digest);
    let read_back = sim
        .ws
        .read_blob(&digest, 1024)
        .await
        .expect("readable after GC race");
    assert_eq!(read_back, payload);

    // Start branch watcher so create_project observes checkout head.
    sim.ws.jobs.spawn(Arc::clone(&sim.ws).watch_branches());
    // Scratch GC racing project root adoption on a stale scratch directory.
    let stale_scratch = sim.ws.scratch.join("adopted-root");
    fs::create_dir_all(&stale_scratch).expect("create stale scratch");
    age_file(&stale_scratch);
    let race = Arc::new(Barrier::new(2));
    let gc_task = {
        let ws = Arc::clone(&sim.ws);
        let race = Arc::clone(&race);
        tokio::spawn(async move {
            race.wait().await;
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
    };
    let adopt_path = stale_scratch.to_string_lossy().into_owned();
    race.wait().await;
    let adopted = sim
        .ws
        .create_project(&adopt_path, Some("Adopted".to_owned()))
        .await;
    gc_task.await.expect("join gc").expect("gc pass");

    // Either adoption won before GC (directory + project intact) or GC removed
    // it cleanly before adoption validated existence — never a registered
    // project pointing at a deleted directory!
    if let Ok(project) = adopted {
        assert!(
            Path::new(&project.path).is_dir(),
            "registered project lost its directory"
        );
        sim.ws.reconcile_periodic().await;
        assert!(
            Path::new(&project.path).is_dir(),
            "subsequent GC removed adopted project root"
        );
        let stored = sim
            .ws
            .read_project(&project.path)
            .await
            .expect("project row");
        assert_eq!(stored.name, "Adopted");
    } else {
        assert!(!stale_scratch.exists());
    }
    sim.ws.shutdown().await;
}

/// 5. Clean restart settles crashed runs, preserves pending configuration, and
/// seeds quota FIFO lines in strict queued-run order before any worker runs.
#[tokio::test]
async fn clean_restart_restores_pending_configuration_and_quota_fifo() {
    let mut quota_groups = BTreeMap::new();
    quota_groups.insert("gpu".to_owned(), 1);
    let sim = Sim::open_with_quota(echo_harness(), quota_groups).await;

    let pending_cfg = threads::Configuration {
        id: uuid::Uuid::now_v7(),
        changes: vec![OptionChange {
            option: "model".to_owned(),
            value: OptionValue::Select("m1".to_owned()),
        }],
    };
    let thread_a = sim
        .seed_thread(
            "echo",
            threads::SavedSession {
                configurations: vec![pending_cfg.clone()],
                ..threads::SavedSession::default()
            },
        )
        .await;
    let crashed_run = sim.seed_run(thread_a, "running", "crashed").await;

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

    let sim = sim.restart().await;

    // 1. Crashed run settled as Interrupted (releases quota slot).
    let crashed_status = sim
        .ws
        .db
        .read(async move |db| runs::status(db, thread_a, crashed_run).await)
        .await
        .expect("read status");
    assert_eq!(crashed_status, Some(RunStatus::Interrupted));

    // 2. Pending configuration on thread A survived restart.
    let pending = sim
        .ws
        .db
        .read(async |db| threads::pending_configurations(db).await)
        .await
        .expect("pending configs");
    assert_eq!(pending, vec![(thread_a, pending_cfg.id)]);

    // 3. Queued threads restored in strict FIFO order: older queued runs
    // [B, C, D] precede the recovery continuation queued for interrupted A,
    // and Capacity enforces that exact order without jumping ahead.
    let queued = sim
        .ws
        .db
        .read(async |db| runs::queued_threads(db).await)
        .await
        .expect("queued threads");
    assert_eq!(queued, vec![thread_b, thread_c, thread_d, thread_a]);

    let (mut capacity, _waits) = Capacity::new(BTreeMap::from([("gpu".to_owned(), 1)]));
    for thread in &queued {
        capacity.enqueue(*thread, "gpu".to_owned());
    }
    assert_eq!(
        capacity.admit(thread_a, Some("gpu".to_owned())),
        Decision::StillQueued
    );
    assert_eq!(
        capacity.admit(thread_d, Some("gpu".to_owned())),
        Decision::StillQueued
    );
    assert_eq!(
        capacity.admit(thread_c, Some("gpu".to_owned())),
        Decision::StillQueued
    );
    let mut order = Vec::new();
    for expected in [thread_b, thread_c, thread_d, thread_a] {
        assert_eq!(
            capacity.admit(expected, Some("gpu".to_owned())),
            Decision::Admitted
        );
        capacity.confirm(expected);
        order.push(expected);
        capacity.release(expected);
    }
    assert_eq!(order, vec![thread_b, thread_c, thread_d, thread_a]);
    sim.ws.shutdown().await;
}

/// 6. Late remote delivery after cancel is fenced (execution count = 0), while
/// cancel after accepted delivery returns that exact delivery and stops it.
#[tokio::test]
async fn late_remote_delivery_after_cancel_is_fenced() {
    let sim = Sim::open_with_quota(echo_harness(), BTreeMap::new()).await;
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
                child: Some(fenced_child),
                title: Some("late".to_owned()),
                prompt: Some(Prompt::new("must not run")),
                request_id: Some(fenced_key),
                parent: Some(parent),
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
                child: Some(accepted_child),
                title: Some("accepted".to_owned()),
                prompt: Some(Prompt::new("already accepted")),
                request_id: Some(accepted_key.clone()),
                parent: Some(parent),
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

/// 7. Broadcast lag during baseline paging forces a resync whose folded
/// replica matches a fresh snapshot identically.
#[tokio::test]
async fn broadcast_lag_during_baseline_paging_resyncs_to_fresh_replica() {
    let sim = Sim::open().await;
    let initial = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let mut baseline = sim.ws.snapshot().await.expect("initial baseline");
    assert!(baseline.changes.iter().any(
        |change| matches!(change, WorkspaceChange::ThreadUpsert { thread } if thread.id == initial)
    ));

    // Pause baseline paging at a barrier while > BROADCAST_CAPACITY commits
    // overflow the pinned broadcast receiver.
    let barrier = Arc::new(Barrier::new(2));
    let burst_ws = Arc::clone(&sim.ws);
    let burst_barrier = Arc::clone(&barrier);
    let writer = tokio::spawn(async move {
        let mut created = Vec::new();
        for index in 0..(BROADCAST_CAPACITY + 24) {
            let thread = ThreadId::new();
            let title = format!("burst-{index}");
            let cwd = burst_ws.cwd.to_string_lossy().into_owned();
            let session = super::json(&threads::SavedSession::default()).expect("session");
            burst_ws
                .db
                .write(async move |tx| {
                    let id = thread.stored();
                    let now = super::now();
                    sqlx::query!(
                        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, session)
                         VALUES (?1, ?2, 1, 'echo', ?3, ?4, ?5)",
                        id,
                        title,
                        cwd,
                        now,
                        session,
                    )
                    .execute(&mut **tx)
                    .await?;
                    Ok(())
                })
                .await
                .expect("insert burst thread");
            created.push(thread);
        }
        burst_barrier.wait().await;
        created
    });
    barrier.wait().await;
    let created = writer.await.expect("join burst");

    // Receiver deterministically observes Lagged.
    let lagged = loop {
        match baseline.updates.recv().await {
            Err(broadcast::error::RecvError::Lagged(skipped)) => break skipped,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Closed) => panic!("broadcast closed unexpectedly"),
        }
    };
    assert!(lagged > 0);

    // Discard partial baseline, take a fresh baseline, apply one post-resync
    // live delta, and verify exact replica equality with a fresh snapshot.
    let mut resynced = sim.ws.snapshot().await.expect("resync baseline");
    let mut replica_threads = collect_threads(resynced.changes);

    let post_thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    while let Ok(change) = resynced.updates.try_recv() {
        apply_committed_change(&mut replica_threads, resynced.seq, change);
    }

    let fresh = sim.ws.snapshot().await.expect("fresh snapshot");
    let fresh_threads = collect_threads(fresh.changes);

    assert_eq!(replica_threads, fresh_threads);
    let expected_ids: BTreeSet<ThreadId> =
        created.into_iter().chain([initial, post_thread]).collect();
    let actual_ids: BTreeSet<ThreadId> = replica_threads.keys().copied().collect();
    assert_eq!(actual_ids, expected_ids);
    sim.ws.shutdown().await;
}

fn collect_threads(changes: Vec<WorkspaceChange>) -> BTreeMap<ThreadId, String> {
    let mut threads = BTreeMap::new();
    for change in changes {
        apply_workspace_change(&mut threads, change);
    }
    threads
}

fn apply_committed_change(threads: &mut BTreeMap<ThreadId, String>, base_seq: u64, change: Change) {
    let Change::Committed(records) = change else {
        return;
    };
    for record in records
        .iter()
        .filter(|rec| rec.seq > base_seq && rec.thread.is_none())
    {
        let change: WorkspaceChange =
            serde_json::from_str(record.change.get()).expect("decode workspace change");
        apply_workspace_change(threads, change);
    }
}

fn apply_workspace_change(threads: &mut BTreeMap<ThreadId, String>, change: WorkspaceChange) {
    match change {
        WorkspaceChange::ThreadUpsert { thread } => {
            threads.insert(thread.id, thread.title);
        }
        WorkspaceChange::ThreadRemoved { thread } => {
            threads.remove(&thread);
        }
        WorkspaceChange::ProjectUpsert { .. }
        | WorkspaceChange::ProjectRemoved { .. }
        | WorkspaceChange::ChildUpsert { .. }
        | WorkspaceChange::ChildRemoved { .. }
        | WorkspaceChange::DraftSummaryUpsert { .. }
        | WorkspaceChange::DraftRemoved { .. }
        | WorkspaceChange::Resync => {}
    }
}
