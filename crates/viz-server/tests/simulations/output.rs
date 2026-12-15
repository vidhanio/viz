//! Turn output under failed and lost commit acknowledgements.
//!
//! A turn on the real echo harness reports one tool call per batch, each batch
//! revising the call before it. One batch's commit fails, or commits and loses
//! its acknowledgement, at each position; then the turn settles, or the server
//! crashes before it can. Afterwards:
//!
//! - every tool call is stored once, however often its batch was offered;
//! - a settled turn stored every call and revision it produced;
//! - a crashed turn stored every call it acknowledged, and nothing else.

use std::{collections::BTreeMap, fs};

use sqlx::Row as _;
use viz_acp::{Body, Output, OutputBatch, Prompt as SessionPrompt};
use viz_protocol::{Prompt as TextPrompt, RunId, ThreadId};
use viz_server::test_util::TestError;

use super::support::{SeedRun, Sim};

#[derive(Debug, Clone, Copy)]
enum Fault {
    /// The commit fails: nothing is stored.
    Fail,
    /// The commit succeeds and its acknowledgement is lost.
    LoseAck,
}

#[derive(Debug, Clone, Copy)]
struct Case {
    /// The publish call that faults.
    at: usize,
    fault: Fault,
    /// The server crashes once the harness returns, before the turn settles.
    crash: bool,
}

/// What one batch offer did.
struct Offer {
    batch: OutputBatch,
    committed: bool,
}

/// The tool calls `batches` carry, with whether any of them revised it.
fn tools<'a>(batches: impl IntoIterator<Item = &'a OutputBatch>) -> BTreeMap<String, bool> {
    let mut tools = BTreeMap::new();
    for output in batches.into_iter().flat_map(|batch| &batch.entries) {
        let (id, revised) = match output {
            Output::Entry(entry) => {
                let Body::Tool(call) = &entry.body else {
                    continue;
                };
                (&call.id, call.title.ends_with("revised"))
            }
            Output::ToolPatch(patch) => (&patch.id, true),
        };
        *tools.entry(id.clone()).or_default() |= revised;
    }
    tools
}

/// Each of `thread`'s stored tool calls, with whether it is revised, and how
/// many entries store it.
async fn stored_tools(sim: &Sim, thread: ThreadId) -> BTreeMap<String, (bool, i64)> {
    sim.read(async move |db| {
        let rows = sqlx::query(
            "SELECT tool_call,
                max(data LIKE '%revised%') AS revised,
                count(*) AS count
             FROM entries
             WHERE thread = ?1 AND tool_call IS NOT NULL GROUP BY tool_call",
        )
        .bind(thread.as_uuid().into_bytes().to_vec())
        .fetch_all(&mut *db)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get::<String, _>("tool_call")?,
                    (
                        row.try_get::<i64, _>("revised")? != 0,
                        row.try_get::<i64, _>("count")?,
                    ),
                ))
            })
            .collect::<Result<BTreeMap<_, _>, TestError>>()
    })
    .await
    .expect("read the stored tools")
}

/// Runs one turn under `case`, returning every offer and the batches the
/// turn handed back unacknowledged.
async fn turn(
    sim: &Sim,
    thread: ThreadId,
    run: RunId,
    case: Case,
) -> (Vec<Offer>, Vec<OutputBatch>) {
    let mut session = sim.open_session("echo").await.expect("open the session");
    let id = session.id().to_owned();
    let control = session.control();
    let gate = sim.dir().join("gate");
    let prompt = TextPrompt::new(format!("paced {}", gate.display()));
    let turn = sim
        .bind_running_turn(run)
        .await
        .expect("bind the running turn");
    let attempt = turn.attempt();
    let message = session
        .render_prompt(&prompt, sim.cwd(), &[])
        .await
        .expect("render prompt");
    let mut offers = Vec::new();
    let finished = session
        .prompt(
            SessionPrompt {
                message,
                turn: run.to_string(),
                cancel: turn.cancel(),
                steer: turn.steer(),
                retry: None,
            },
            |batch: OutputBatch, live| {
                let fault = (offers.len() == case.at).then_some(case.fault);
                // The harness reports its next step once this batch arrives.
                fs::write(format!("{}.{}", gate.display(), offers.len() + 1), "")
                    .expect("open the next gate");
                offers.push(Offer {
                    batch: batch.clone(),
                    committed: !matches!(fault, Some(Fault::Fail)),
                });
                let sim = sim.handle();
                let id = id.clone();
                let control = control.clone();
                async move {
                    if matches!(fault, Some(Fault::Fail)) {
                        return Err(TestError::unavailable("the commit failed"));
                    }
                    sim.publish_batch(thread, attempt, &id, &control, batch, live)
                        .await?;
                    match fault {
                        Some(Fault::LoseAck) => {
                            Err(TestError::unavailable("the acknowledgement was lost"))
                        }
                        Some(Fault::Fail) | None => Ok(()),
                    }
                }
            },
        )
        .await
        .expect("the turn begins");
    let unacknowledged = finished.output.batches.clone();
    if !case.crash {
        sim.finish_turn(thread, &turn, Some(&control), finished)
            .await
            .expect("settle the turn");
    }
    session.close().await;
    (offers, unacknowledged)
}

async fn run(case: Case) {
    let sim = Sim::echo().await;
    let thread = sim.seed_thread("echo").await;
    let run = sim.seed_run(thread, SeedRun::Running, "paced").await;
    let (offers, unacknowledged) = turn(&sim, thread, run, case).await;
    assert!(
        offers.len() > case.at,
        "{case:?}: the turn ended before its fault"
    );
    let sim = if case.crash {
        sim.restart().await.0
    } else {
        sim
    };
    let mut stored = BTreeMap::new();
    for (tool, (revised, count)) in stored_tools(&sim, thread).await {
        assert_eq!(count, 1, "{case:?}: tool {tool} is stored {count} times");
        stored.insert(tool, revised);
    }
    if case.crash {
        let acknowledged = tools(
            offers
                .iter()
                .filter(|offer| offer.committed)
                .map(|offer| &offer.batch),
        );
        assert_eq!(
            stored.keys().collect::<Vec<_>>(),
            acknowledged.keys().collect::<Vec<_>>(),
            "{case:?}: the stored tools"
        );
    } else {
        let produced = tools(
            offers
                .iter()
                .map(|offer| &offer.batch)
                .chain(&unacknowledged),
        );
        assert_eq!(stored, produced, "{case:?}: the stored tools");
    }
    sim.shutdown().await;
}

/// Every fault at every early batch, settled or crashed, keeps each tool
/// call stored once and loses nothing the turn produced or acknowledged.
#[tokio::test(flavor = "multi_thread")]
async fn lost_and_failed_acknowledgements_store_output_once() {
    for at in 0..4 {
        for fault in [Fault::Fail, Fault::LoseAck] {
            for crash in [false, true] {
                run(Case { at, fault, crash }).await;
            }
        }
    }
}
