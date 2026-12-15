//! Transactional settlement guarantees: durable stop intent fences late
//! questions, fallback settlement honors it, and a failed settlement rolls
//! back its final output and terminal transition together.

use sqlx::Row as _;
use viz_acp::{DeliveredPrompt, FinalOutput, Finished, Outcome, Output, OutputBatch};
use viz_protocol::{
    Body, EntryId, RequestBody, RunId, RunStatus, Segment, StopReason, StopScope, StopThread,
    ThreadId, TranscriptEntry,
};
use viz_server::test_util::TestError;

use super::support::{SeedRun, Sim, sqlite};

async fn entry_count(sim: &Sim, thread: ThreadId) -> i64 {
    sim.inner
        .read(async move |db| -> Result<i64, TestError> {
            Ok(
                sqlx::query_scalar("SELECT COUNT(*) FROM entries WHERE thread = ?1")
                    .bind(thread.as_uuid().into_bytes().to_vec())
                    .fetch_one(&mut *db)
                    .await?,
            )
        })
        .await
        .expect("count entries")
}

async fn end_entry(sim: &Sim, thread: ThreadId, run: RunId) -> bool {
    sim.inner
        .read(async move |db| -> Result<bool, TestError> {
            let row = sqlx::query("SELECT end_entry FROM runs WHERE id = ?1 AND thread = ?2")
                .bind(run.as_uuid().into_bytes().to_vec())
                .bind(thread.as_uuid().into_bytes().to_vec())
                .fetch_one(&mut *db)
                .await?;
            Ok(row.try_get::<Option<Vec<u8>>, _>("end_entry")?.is_some())
        })
        .await
        .expect("read the end entry")
}

fn final_output() -> FinalOutput {
    FinalOutput {
        session: "session".to_owned(),
        batches: vec![OutputBatch {
            entries: vec![Output::Entry {
                id: EntryId::new(),
                entry: Box::new(TranscriptEntry {
                    key: "answer".to_owned(),
                    order: 0,
                    body: Body::Text(Segment {
                        text: "the answer".to_owned(),
                        message: "answer".to_owned(),
                        started_at: None,
                        ended_at: None,
                    }),
                }),
            }],
            snapshot: None,
            accepted: None,
            delivered: None,
        }],
    }
}

/// A question cannot be admitted between a durable stop commit and the
/// worker observing its in-memory signal.
#[tokio::test]
async fn a_durable_stop_refuses_a_late_question() {
    let sim = Sim::open().await;
    let thread = sim.seed_thread("echo").await;
    let run = sim.seed_run(thread, SeedRun::Running, "prompt").await;
    sim.stop(StopThread {
        thread,
        scope: StopScope::Run { run },
    })
    .await
    .expect("stop intent");
    let admitted = sim
        .admit_request(
            thread,
            run,
            RequestBody::Question {
                message: "should not be admitted".to_owned(),
                fields: Vec::new(),
            },
        )
        .await
        .expect("admission query");
    assert!(admitted.is_none());
    let pending: i64 = sim
        .inner
        .read(async move |db| -> Result<i64, TestError> {
            Ok(
                sqlx::query_scalar("SELECT COUNT(*) FROM run_requests WHERE run = ?1")
                    .bind(run.as_uuid().into_bytes().to_vec())
                    .fetch_one(&mut *db)
                    .await?,
            )
        })
        .await
        .expect("pending requests");
    assert_eq!(pending, 0);
    sim.shutdown().await;
}

/// The bare fallback still honors a durable stop that committed before the
/// normal orphaned settlement failed.
#[tokio::test]
async fn the_fallback_settles_a_stopped_run_cancelled() {
    let sim = Sim::open().await;
    let thread = sim.seed_thread("echo").await;
    let run = sim.seed_run(thread, SeedRun::Running, "prompt").await;
    sim.stop(StopThread {
        thread,
        scope: StopScope::Run { run },
    })
    .await
    .expect("stop intent");
    let entries_before = entry_count(&sim, thread).await;
    let mut db = sqlite(&sim).await.expect("state database");
    sqlx::raw_sql(
        "CREATE TRIGGER fail_end_entry BEFORE INSERT ON entries BEGIN
             SELECT RAISE(ABORT, 'injected end entry failure');
         END;",
    )
    .execute(&mut db)
    .await
    .expect("trigger");
    drop(db);

    sim.abandon(thread, run, "injected settlement failure")
        .await
        .expect("abandon");

    assert_eq!(
        sim.run_status(thread, run).await.expect("read run status"),
        Some(RunStatus::Cancelled)
    );
    assert!(!end_entry(&sim, thread, run).await);
    assert_eq!(entry_count(&sim, thread).await, entries_before);
    sim.shutdown().await;
}

/// A failed settlement transaction leaves neither the answer entry nor a
/// terminal run: both commit together or not at all.
#[tokio::test]
async fn a_failed_settlement_rolls_back_the_final_batch() {
    let sim = Sim::open().await;
    let thread = sim.seed_thread("echo").await;
    let run = sim.seed_run(thread, SeedRun::Running, "prompt").await;
    let turn = sim.bind_running_turn(run).await.expect("bind running turn");
    let entries_before = entry_count(&sim, thread).await;
    let mut db = sqlite(&sim).await.expect("state database");
    sqlx::raw_sql(
        "CREATE TRIGGER fail_settlement BEFORE UPDATE ON runs
         WHEN NEW.status <> 'running' BEGIN
             SELECT RAISE(ABORT, 'injected settlement failure');
         END;",
    )
    .execute(&mut db)
    .await
    .expect("trigger");
    drop(db);

    let finished = Finished {
        outcome: Ok(Outcome {
            answer: "the answer".to_owned(),
            stop_reason: StopReason::EndTurn,
            usage: None,
        }),
        output: final_output(),
        delivered: Some(DeliveredPrompt::Own),
    };
    sim.finish_turn(thread, &turn, None, finished)
        .await
        .expect_err("the injected settlement failure was ignored");

    assert_eq!(
        sim.run_status(thread, run).await.expect("read run status"),
        Some(RunStatus::Running)
    );
    assert!(!end_entry(&sim, thread, run).await);
    assert_eq!(
        entry_count(&sim, thread).await,
        entries_before,
        "the answer entry survived the rolled-back settlement"
    );
    sim.shutdown().await;
}
