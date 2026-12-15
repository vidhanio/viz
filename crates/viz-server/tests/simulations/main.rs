//! Deterministic barrier simulations for critical concurrency interleavings.
//!
//! Each scenario drives a real [`viz_server::test_util::Sim`] and SQLite
//! database, ordering the race with barriers and reservation guards rather than
//! timing sleeps, and asserts exact observable outcomes: prompts the harness
//! actually received, readable bytes, retained draft text, terminal outcomes,
//! and the queued work a restarted supervisor resumes.

#![expect(
    clippy::too_many_lines,
    reason = "multi-step deterministic concurrency simulations read top to bottom"
)]
#![expect(
    clippy::multiple_inherent_impl,
    reason = "fold helpers extend the shared simulation harness"
)]

mod fold;
mod machine;
mod output;
mod settlement;
mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use support::*;
use tokio::sync::Barrier;
use viz_protocol::{
    CancelDelivery, DeliveryCancelled, EntryAnchor, EntryData, IdempotencyKey, LaunchIdentity,
    LaunchThread, Launched, OptionChange, OptionValue, Prompt, RunStatus, SendInput, StopScope,
    StopThread, ThreadDeleted, ThreadId, WaitEnd, WaitUntil, WorktreeTarget,
};
use viz_server::test_util::{
    BlobFindGate, Gated, PendingConfiguration, RESUME_PROMPT, Sim as TestSim, TestError,
    WorktreeRemoval,
};

/// 1. Duplicate merged steering delivery before and after claim replays the
/// exact merged run, the harness executes it exactly once, and key reuse with
/// new text is refused.
#[tokio::test]
async fn merged_steering_delivery_before_and_after_claim() {
    let sim = Sim::echo().await;
    let thread = sim.seed_thread("echo").await;
    let active = sim.seed_run(thread, SeedRun::Running, "active").await;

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
    let run_a = sim.send(send_a.clone()).await.expect("send A").run;
    let run_b = sim.send(send_b.clone()).await.expect("send B").run;
    assert_eq!(run_a, run_b);

    // Concurrent replay of key B before claim using a deterministic barrier.
    let barrier = Arc::new(Barrier::new(2));
    let retry_before = {
        let sim = sim.handle();
        let req = send_b.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            sim.send(req).await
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

    // Stop the active run, then restart so recovery settles it and the real
    // supervisor claims and executes the merged run.
    sim.stop(StopThread {
        thread,
        scope: StopScope::Run { run: active },
    })
    .await
    .expect("stop active");
    let (sim, supervisor) = sim.restart().await;
    sim.resume(supervisor);
    let finished = sim
        .wait_run(thread, Some(run_a), WaitUntil::Done, RUN_TIMEOUT)
        .await
        .expect("wait for the merged run");
    assert_eq!(finished.end, WaitEnd::Done, "the merged run did not finish");
    assert_eq!(
        finished.run.map(|run| run.state.status()),
        Some(RunStatus::Completed)
    );

    // Replay both keys after the claim: still run A, and nothing executes.
    let after_b = sim.send(send_b).await.expect("replay B after claim");
    assert_eq!(after_b.run, run_a);
    let after_a = sim.send(send_a).await.expect("replay A after claim");
    assert_eq!(after_a.run, run_a);
    sim.settle(thread).await;
    assert_eq!(sim.run_count(thread).await, 2);
    let executed = sim.executed();
    assert_eq!(executed.len(), 1, "the merged run executed once");
    assert!(
        executed[0].ends_with("part one\n\npart two"),
        "the harness ran {:?}",
        executed[0]
    );

    // Reusing key B with different content is refused.
    let mismatch = sim
        .send(SendInput {
            thread,
            prompt: Some(Prompt::new("mutated")),
            request_id: Some(key_b),
        })
        .await;
    mismatch.expect_err("key reuse with different prompt must fail");
    sim.shutdown().await;
}

/// 2. The real production collector races a same-digest upload and both orders
/// of a project adopting a stale scratch directory: a reupload before the
/// collector's final check keeps its rows and bytes, an upload behind the
/// collector's reservation publishes after the unlink, and no project points
/// at a deleted directory.
#[tokio::test]
async fn gc_races_same_digest_put_and_scratch_project_adoption() {
    let sim = Sim::open().await;
    let payload = b"barrier-verified blob bytes".to_vec();
    let info = sim
        .put_blob(
            "note.txt".to_owned(),
            "text/plain".to_owned(),
            payload.clone(),
        )
        .await
        .expect("initial put");
    let digest = info.reference.blob.clone();
    let path = sim.blob_path(&digest);

    sim.install_gc_audit().await;

    // Found unreferenced on a reader, then uploaded again before the collector
    // reserves it: the final check sees the refreshed row.
    sim.age_blobs().await;
    age_file(&path);
    let find_gate = Arc::new(BlobFindGate::default());
    let collector = sim.collect_with_blob_find_gate(Arc::clone(&find_gate));
    find_gate.found().await;
    let refreshed = sim
        .put_blob(
            "note.txt".to_owned(),
            "text/plain".to_owned(),
            payload.clone(),
        )
        .await
        .expect("reupload before the final check");
    assert_eq!(refreshed.reference.blob, digest);
    find_gate.resume();
    collector.await.expect("join gc").expect("gc pass");
    assert!(path.exists(), "a refreshed blob lost its bytes");
    assert!(sim.blob_row_exists(&digest).await);
    assert!(
        sim.gc_audit().await.is_empty(),
        "the collector deleted a refreshed blob row"
    );

    // The collector owns the digest; the same-digest upload queues behind it,
    // and publishes only after the collector's delete and unlink.
    sim.age_blobs().await;
    age_file(&path);
    let mut gate = sim.gate(&path);
    let collector = sim.collect();
    assert_eq!(gate.next().await, Gated::Granted);
    let putter = {
        let sim = sim.handle();
        let bytes = payload.clone();
        tokio::spawn(async move {
            sim.put_blob("note.txt".to_owned(), "text/plain".to_owned(), bytes)
                .await
        })
    };
    assert_eq!(gate.next().await, Gated::Queued);
    gate.open();
    collector.await.expect("join gc").expect("gc pass");
    let republished = putter.await.expect("join put").expect("republish succeeds");
    assert_eq!(republished.reference.blob, digest);
    let read_back = sim
        .read_blob_content(&republished.reference.blob, 1024)
        .await
        .expect("readable after GC race");
    assert_eq!(read_back, payload);
    assert!(sim.blob_row_exists(&digest).await);
    let audit = sim.gc_audit().await;
    assert_eq!(
        audit,
        [format!("delete:{digest}"), format!("insert:{digest}")],
        "the collector did not delete the old row before the queued upload"
    );

    // Branch watching settles a new project's checkout head.
    sim.spawn_branch_watch();

    // The collector reserves a stale scratch directory first: the adoption
    // queues behind it and then finds the directory swept.
    let swept = sim.stale_scratch("swept-root");
    let mut gate = sim.gate(&swept);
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
    let projects = sim.list_projects().await.expect("list projects");
    assert!(projects.projects.is_empty(), "a project lost its directory");

    // The adoption reserves the directory first: the collector skips it, and
    // once the project commits its reference keeps the directory.
    let adopted = sim.stale_scratch("adopted-root");
    let mut gate = sim.gate(&adopted);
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
    sim.shutdown().await;
}

/// 5. Clean restart settles crashed runs, preserves pending configuration, and
/// the restarted supervisor runs every queued input once, each thread's
/// continuation only after its configuration applies.
#[tokio::test]
async fn clean_restart_restores_pending_configuration_and_queued_runs() {
    let sim = Sim::echo().await;

    let pending_cfg = PendingConfiguration {
        harness: None,
        changes: vec![OptionChange {
            option: "model".to_owned(),
            value: OptionValue::Select("deep".to_owned()),
        }],
    };
    let thread_a = sim.seed_thread("echo").await;
    let thread_b = sim.seed_thread("echo").await;
    let thread_c = sim.seed_thread("echo").await;
    let thread_d = sim.seed_thread("echo").await;
    let _run_b = sim.seed_run(thread_b, SeedRun::Queued, "first").await;
    let _run_c = sim.seed_run(thread_c, SeedRun::Queued, "second").await;
    let _run_d = sim.seed_run(thread_d, SeedRun::Queued, "third").await;
    let crashed_run = sim.seed_run(thread_a, SeedRun::Running, "crashed").await;
    sim.enqueue_configuration(
        thread_a,
        pending_cfg.harness.clone(),
        pending_cfg.changes.clone(),
    )
    .await
    .expect("queue the pending configuration");

    let (sim, supervisor) = sim.restart().await;

    // 1. Crashed run settled as Interrupted.
    let crashed_status = sim
        .run_status(thread_a, crashed_run)
        .await
        .expect("read status");
    assert_eq!(crashed_status, Some(RunStatus::Interrupted));

    // 2. The pending configuration on thread A survived restart.
    let pending = sim
        .pending_configurations(thread_a)
        .await
        .expect("pending configs");
    assert_eq!(pending, vec![pending_cfg]);

    // 3. The queue restored in strict FIFO order: older queued runs [B, C, D]
    // precede thread A's queued configuration and recovery continuation.
    let queued = sim.threads_with_work().await.expect("threads with work");
    assert_eq!(queued, vec![thread_b, thread_c, thread_d, thread_a]);

    // 4. The restarted supervisor runs the threads concurrently, each queued
    // input once, and A's priority-1 continuation precedes its configuration.
    sim.resume(supervisor);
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
        .pending_configurations(thread_a)
        .await
        .expect("pending configs");
    assert!(
        pending.is_empty(),
        "the pending configuration never applied"
    );
    sim.shutdown().await;
}

#[tokio::test]
async fn restart_applies_an_idle_harness_switch_without_input() {
    let sim = Sim::echo().await;
    let thread = sim.seed_thread("echo").await;
    sim.enqueue_configuration(thread, Some("relay".to_owned()), Vec::new())
        .await
        .expect("commit switch without a supervisor");

    let (sim, supervisor) = sim.restart().await;
    let mut changes = sim.subscribe();
    sim.resume(supervisor);
    tokio::time::timeout(RUN_TIMEOUT, async {
        loop {
            let harness = sim.thread_harness(thread).await.expect("read harness");
            if harness == "relay" {
                break;
            }
            changes.next_touching(thread).await;
        }
    })
    .await
    .expect("idle switch never applied");
    sim.shutdown().await;
}

/// 6. Late remote delivery after cancel is fenced (execution count = 0), while
/// cancel after accepted delivery returns that exact delivery and stops it.
#[tokio::test]
async fn late_remote_delivery_after_cancel_is_fenced() {
    let sim = Sim::echo().await;
    let parent = ThreadId::new();

    // Case A: cancel commits before late launch arrives.
    let fenced_child = ThreadId::new();
    let fenced_key = IdempotencyKey::generate();
    let barrier = Arc::new(Barrier::new(2));
    let cancel_task = {
        let sim = sim.handle();
        let key = fenced_key.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            let decision = sim
                .cancel_delivery_from_peer(
                    "origin",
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
        .launch_from_peer(
            "origin",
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
        .launch_from_peer(
            "origin",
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
        .cancel_delivery_from_peer(
            "origin",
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
        .cancel_delivery_from_peer(
            "origin",
            CancelDelivery {
                thread: accepted_child,
                request_id: accepted_key,
            },
        )
        .await
        .expect("retry cancel");
    assert_eq!(retry, decision);
    assert_eq!(
        sim.run_status(accepted_child, run).await.expect("status"),
        Some(RunStatus::Cancelled)
    );
    sim.shutdown().await;
}

/// A session open the thread asked for, committed while no supervisor ran,
/// is found by the restarted supervisor's scan with no notification to
/// deliver it. The task clears the request only once the open has run, and
/// the open recorded no setup failure.
#[tokio::test]
async fn a_requested_open_survives_a_restart() {
    let sim = Sim::echo().await;
    let thread = sim.seed_thread("echo").await;
    sim.retry_setup(thread).await.expect("request an open");
    let (sim, supervisor) = sim.restart().await;
    let mut changes = sim.subscribe();
    sim.resume(supervisor);
    let opened = async {
        loop {
            let requested = sim.open_requested(thread).await.expect("read the thread");
            let failure = sim.setup_failure(thread).await.expect("read setup failure");
            if !requested {
                return failure;
            }
            changes.next_touching(thread).await;
        }
    };
    let failure = tokio::time::timeout(RUN_TIMEOUT, opened)
        .await
        .expect("the requested open ran after the restart");
    assert_eq!(failure, None, "the requested open failed");
    sim.shutdown().await;
}

/// A prompt a v2 harness accepted is in its session: the restart that cut it
/// short continues it without resending it, where an unconfirmed prompt is
/// resent under its key (`a_crashed_v2_prompt_is_retried_under_its_key_
/// without_running_twice` in the ACP smoke tests).
#[tokio::test]
async fn an_accepted_v2_prompt_continues_without_a_resend() {
    let sim = Sim::echo_v2().await;
    let thread = sim.seed_thread("echo").await;
    let (sim, supervisor) = sim.restart().await;
    sim.resume(supervisor);
    let send = |text: String| SendInput {
        thread,
        prompt: Some(Prompt::new(text)),
        request_id: Some(IdempotencyKey::generate()),
    };
    // The first prompt makes the session one the harness has saved.
    sim.send(send("hello".to_owned()))
        .await
        .expect("send hello");
    sim.settle(thread).await;
    let held = format!("hold {}", sim.dir().join("release").display());
    let run = sim.send(send(held.clone())).await.expect("send").run;
    // Acceptance is bookkeeping no projection shows and no owner acts on,
    // so it publishes nothing to wait for.
    let accepted = async {
        loop {
            if sim.run_accepted(run).await.expect("read the run") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(RUN_TIMEOUT, accepted)
        .await
        .expect("the harness accepted the held prompt");

    let (sim, supervisor) = sim.restart().await;
    let retries = sim.resume_retries(thread).await.expect("read the resume");
    assert_eq!(retries, None, "the resume retries an accepted prompt");
    sim.resume(supervisor);
    sim.settle(thread).await;
    let log = |name: &str| -> Vec<String> {
        match fs::read_to_string(sim.cwd().join(format!(".echo-acp-v2-{name}"))) {
            Ok(log) => log
                .lines()
                .map(|line| serde_json::from_str(line).expect("a logged prompt"))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => failed(Err(error), "reading the prompt log"),
        }
    };
    assert_eq!(
        log("deduplicated"),
        Vec::<String>::new(),
        "the prompt was resent"
    );
    assert_eq!(
        log("executed"),
        ["hello".to_owned(), held, RESUME_PROMPT.to_owned()],
        "the harness ran the accepted prompt again"
    );
    sim.shutdown().await;
}

#[tokio::test]
async fn recovery_stops_after_three_silent_interruptions() {
    let mut sim = Sim::echo().await;
    let thread = sim.seed_thread("echo").await;
    sim.seed_run(thread, SeedRun::Queued, "original").await;

    // Claim each queued continuation without letting the harness finish it.
    // Output on the third attempt buys another three silent attempts.
    for attempt in 1..=6 {
        let (_, prompt) = sim
            .claim_queued_prompt(thread)
            .await
            .expect("claim the queued prompt");
        if attempt > 1 {
            assert_eq!(prompt, Prompt::new(RESUME_PROMPT));
        }
        if attempt == 3 {
            sim.append_text_entry(thread, "partial answer")
                .await
                .expect("commit progress");
        }
        sim = sim.restart().await.0;
    }
    assert_eq!(sim.run_count(thread).await, 6, "no seventh attempt");
    let page = sim
        .entries(thread, EntryAnchor::Latest, 1)
        .await
        .expect("read last entry");
    assert!(matches!(&page.entries.last().expect("settlement").data,
        EntryData::Run(end) if end.error.as_deref().is_some_and(|error| error.contains("3 interruptions without progress"))));

    let (sim, supervisor) = sim.restart().await;
    sim.resume(supervisor);
    sim.send(SendInput {
        thread,
        prompt: Some(Prompt::new("try again")),
        request_id: Some(IdempotencyKey::generate()),
    })
    .await
    .expect("send new input");
    sim.settle(thread).await;
    assert!(matches!(sim.executed().as_slice(), [prompt] if prompt.ends_with("try again")));
}

fn placement_project(sim: &Sim) -> PathBuf {
    let repo = sim.dir().join("placement-project");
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
    let target = WorktreeTarget::New {
        base: None,
        branch: None,
    };
    let first = sim
        .place_unbound(thread, "retry", project, &repo, &target)
        .await
        .expect("create checkout");
    let checkout = first.worktree();
    drop(first);
    let (sim, _) = sim.restart().await;
    assert_eq!(
        TestSim::worktrees_in(&repo)
            .await
            .expect("after restart")
            .len(),
        1
    );
    let registered = project.to_owned();
    sim.write(move |mut tx| async move {
        tx.insert_project(&registered, "demo").await?;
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
    let launched = sim
        .launch_from_peer("origin", request.clone())
        .await
        .expect("retry");
    assert_eq!(launched.thread, thread);
    let (sim, _) = sim.restart().await;
    let replay = sim
        .launch_from_peer("origin", request)
        .await
        .expect("replay");
    assert_eq!(replay.thread, thread);
    let entries = TestSim::worktrees_in(&repo).await.expect("after replay");
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| Some(&entry.path) == checkout.as_ref())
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
        sim.write(move |mut tx| async move {
            tx.insert_project(&registered, "demo").await?;
            tx.commit(())
        })
        .await
        .expect("register");
        let (sim, supervisor) = sim.restart().await;
        sim.resume(supervisor);
        let thread = sim
            .launch_from_peer(
                "origin",
                LaunchThread {
                    title: Some("remove".to_owned()),
                    placement: viz_protocol::Placement::Existing(project),
                    worktree: Some(WorktreeTarget::New {
                        base: None,
                        branch: None,
                    }),
                    ..LaunchThread::default()
                },
            )
            .await
            .expect("launch")
            .thread;
        let checkout = TestSim::worktrees_in(&repo)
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
            sim.delete(thread, WorktreeRemoval::Remove)
                .await
                .expect("delete"),
            ThreadDeleted::RemovalFailed { .. }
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
        assert_eq!(
            TestSim::worktrees_in(&repo).await.expect("recovered").len(),
            1
        );
        assert_eq!(git(&["branch", "--list", &branch]), Vec::<u8>::new());
        sim.read(async move |db| -> Result<(), TestError> {
            let key = thread.as_uuid().into_bytes().to_vec();
            assert!(
                sqlx::query("SELECT id FROM threads WHERE id = ?")
                    .bind(key.as_slice())
                    .fetch_optional(&mut *db)
                    .await?
                    .is_none()
            );
            assert!(
                sqlx::query("SELECT thread FROM unbound_checkouts WHERE thread = ?")
                    .bind(key.as_slice())
                    .fetch_optional(&mut *db)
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
