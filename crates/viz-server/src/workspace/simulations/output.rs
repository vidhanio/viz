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

use std::{collections::BTreeMap, fs, sync::Arc};

use tokio_util::sync::CancellationToken;
use viz_acp::{Body, OutputBatch, TerminalAccess};
use viz_protocol::{RunId, ThreadId};

use super::Sim;
use crate::{
    acp::{Output, Prompt, Session},
    error::Error,
    workspace::{
        StoredId as _, runtime::RunBinding, sessions::PresenceUpdate, supervisor::Turn, threads,
    },
};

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
    sim.ws
        .db
        .read(async move |db| {
            let thread_key = thread.stored();
            let rows = sqlx::query!(
                "SELECT tool_call AS \"tool_call!\",
                    max(data LIKE '%revised%') AS \"revised!: bool\",
                    count(*) AS \"count!: i64\"
                 FROM entries
                 WHERE thread = ?1 AND tool_call IS NOT NULL GROUP BY tool_call",
                thread_key
            )
            .fetch_all(&mut *db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|row| (row.tool_call, (row.revised, row.count)))
                .collect())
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
    let (_, config) = sim.ws.harness(Some("echo")).expect("the echo harness");
    let mut session = Session::open(viz_acp::SessionLaunch {
        harnesses: &sim.ws.harness_processes,
        config,
        setup: viz_acp::SessionSetup::new(&sim.config.cwd),
        operation: viz_acp::OpenSession::New,
        events: viz_acp::ClientEvents {
            requests: None,
            notices: None,
            terminals: TerminalAccess::Local,
            tools: None,
        },
    })
    .await
    .expect("open the session");
    let id = session.id().to_owned();
    let control = session.control();
    let lifetime = CancellationToken::new();
    let gate = sim.dir.path().join("gate");
    let prompt = viz_protocol::Prompt::new(format!("paced {}", gate.display()));
    let attempt = sim.running_attempt(run).await;
    let mut turn = Turn::new(run, &lifetime);
    turn.bind(attempt);
    let message = session
        .render_prompt(&prompt, &sim.config.cwd, &[])
        .await
        .expect("render prompt");
    let mut offers = Vec::new();
    let finished = session
        .prompt(
            Prompt {
                message,
                turn: run.to_string(),
                cancel: turn.cancel.clone(),
                steer: turn.steer.clone(),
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
                let (ws, id) = (Arc::clone(&sim.ws), id.clone());
                let presence = PresenceUpdate::of_control(&control);
                async move {
                    if matches!(fault, Some(Fault::Fail)) {
                        return Err(Error::Unavailable("the commit failed".to_owned()));
                    }
                    let binding = RunBinding {
                        thread,
                        attempt,
                        session: &id,
                    };
                    ws.publish(binding, vec![batch], live, presence).await?;
                    match fault {
                        Some(Fault::LoseAck) => Err(Error::Unavailable(
                            "the acknowledgement was lost".to_owned(),
                        )),
                        Some(Fault::Fail) | None => Ok(()),
                    }
                }
            },
        )
        .await
        .expect("the turn begins");
    let unacknowledged = finished.output.batches.clone();
    if !case.crash {
        let presence = PresenceUpdate::of_control(&control);
        sim.ws
            .finish(thread, &turn, Ok(finished), presence)
            .await
            .expect("settle the turn");
    }
    session.close().await;
    (offers, unacknowledged)
}

async fn run(case: Case) {
    let sim = Sim::echo().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let run = sim.seed_run(thread, "running", "paced").await;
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
    sim.ws.shutdown().await;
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
