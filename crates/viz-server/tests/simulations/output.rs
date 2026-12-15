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
use viz_acp::{Body, InstructionsDelivery, Output, OutputBatch, Prompt as SessionPrompt};
use viz_protocol::{
    BlobDigest, EntryAnchor, EntryData, EntryId, Prompt as TextPrompt, RunId, Segment,
    ThreadChange, ThreadId, ToolCall, ToolCallStatus, ToolContent, TranscriptEntry,
};
use viz_server::test_util::{TestError, TestRecord};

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
            Output::Entry { entry, .. } => {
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
                instructions: InstructionsDelivery::Carried,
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

/// Reads `append-tool`'s row: its revision, whether its payload spilled, and
/// its content block texts in order.
async fn stored_append_tool(
    sim: &Sim,
    thread: ThreadId,
) -> Result<(i64, bool, Vec<String>), TestError> {
    let (rev, blob, data) = sim
        .read(async move |db| {
            let row = sqlx::query(
                "SELECT rev, data, payload_blob FROM entries
                 WHERE thread = ?1 AND tool_call = 'append-tool'",
            )
            .bind(thread.as_uuid().into_bytes().to_vec())
            .fetch_one(&mut *db)
            .await?;
            Ok((
                row.try_get::<i64, _>("rev")?,
                row.try_get::<Option<String>, _>("payload_blob")?,
                row.try_get::<String, _>("data")?,
            ))
        })
        .await?;
    let spilled = blob.is_some();
    let bytes = match blob {
        Some(blob) => {
            let digest = blob
                .parse::<BlobDigest>()
                .map_err(|error| TestError::internal(error.to_string()))?;
            sim.read_blob_content(&digest, 4 * 1024 * 1024).await?
        }
        None => data.into_bytes(),
    };
    let data = serde_json::from_slice::<EntryData>(&bytes)
        .map_err(|error| TestError::internal(error.to_string()))?;
    let EntryData::Transcript(entry) = data else {
        return Err(TestError::internal("append-tool is not a transcript entry"));
    };
    let Body::Tool(tool) = entry.body else {
        return Err(TestError::internal("append-tool is not a tool"));
    };
    let texts = tool
        .content
        .iter()
        .filter_map(|content| match content {
            ToolContent::Block(block) => block
                .payload
                .get("text")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            ToolContent::Diff(_) | ToolContent::Terminal(_) | ToolContent::Session { .. } => None,
        })
        .collect();
    Ok((rev, spilled, texts))
}

async fn additive_tool_case(spilled: bool, fault: Fault) {
    let sim = Sim::echo_v2().await;
    let thread = sim.seed_thread("echo").await;
    let size = if spilled { 300_000 } else { 16 };
    let mut session = sim.open_session("echo").await.expect("open the session");
    let id = session.id().to_owned();
    let control = session.control();

    // Turn one commits a completed tool.
    let seed_prompt = format!("seed-tool {size}");
    let seed_run = sim.seed_run(thread, SeedRun::Running, &seed_prompt).await;
    let seed_turn = sim
        .bind_running_turn(seed_run)
        .await
        .expect("bind the seeding turn");
    let attempt = seed_turn.attempt();
    let message = session
        .render_prompt(&TextPrompt::new(&seed_prompt), sim.cwd(), &[])
        .await
        .expect("render seed prompt");
    let finished = session
        .prompt(
            SessionPrompt {
                message,
                instructions: InstructionsDelivery::Omitted,
                turn: seed_run.to_string(),
                cancel: seed_turn.cancel(),
                steer: seed_turn.steer(),
                retry: None,
            },
            |batch: OutputBatch, live| {
                let sim = sim.handle();
                let id = id.clone();
                let control = control.clone();
                async move {
                    sim.publish_batch(thread, attempt, &id, &control, batch, live)
                        .await?;
                    Ok::<(), TestError>(())
                }
            },
        )
        .await
        .expect("the seeding turn begins");
    sim.finish_turn(thread, &seed_turn, Some(&control), finished)
        .await
        .expect("settle the seeding turn");
    let (rev, seed_spilled, texts) = stored_append_tool(&sim, thread)
        .await
        .expect("read seeded tool");
    assert_eq!(rev, 0, "{spilled}/{fault:?}: the seed revision");
    assert_eq!(seed_spilled, spilled, "{spilled}/{fault:?}: the seed spill");
    assert_eq!(texts.concat(), "A".repeat(size));

    // Turn two appends a chunk to that earlier turn's tool.
    let gate = sim.dir().join("append-gate");
    let append_prompt = format!("append-tool {}", gate.display());
    let append_run = sim.seed_run(thread, SeedRun::Running, &append_prompt).await;
    let append_turn = sim
        .bind_running_turn(append_run)
        .await
        .expect("bind the appending turn");
    let attempt = append_turn.attempt();
    let message = session
        .render_prompt(&TextPrompt::new(&append_prompt), sim.cwd(), &[])
        .await
        .expect("render append prompt");
    let mut offers = 0usize;
    let mut faulted_patch = false;
    let finished = session
        .prompt(
            SessionPrompt {
                message,
                instructions: InstructionsDelivery::Omitted,
                turn: append_run.to_string(),
                cancel: append_turn.cancel(),
                steer: append_turn.steer(),
                retry: None,
            },
            |batch: OutputBatch, live| {
                let index = offers;
                offers += 1;
                if index == 0 {
                    faulted_patch = batch
                        .entries
                        .iter()
                        .any(|output| matches!(output, Output::ToolPatch(_)));
                    fs::write(&gate, "").expect("release the append gate");
                }
                let sim = sim.handle();
                let id = id.clone();
                let control = control.clone();
                async move {
                    if index == 0 && matches!(fault, Fault::Fail) {
                        return Err(TestError::unavailable("the commit failed"));
                    }
                    sim.publish_batch(thread, attempt, &id, &control, batch, live)
                        .await?;
                    if index == 0 {
                        return Err(TestError::unavailable("the acknowledgement was lost"));
                    }
                    Ok(())
                }
            },
        )
        .await
        .expect("the appending turn begins");
    assert!(
        offers > 0,
        "{spilled}/{fault:?}: the tool chunk never published (outcome={:?})",
        finished.outcome
    );
    assert!(
        faulted_patch,
        "{spilled}/{fault:?}: the faulted batch did not carry a ToolPatch"
    );
    sim.finish_turn(thread, &append_turn, Some(&control), finished)
        .await
        .expect("settle the appending turn");
    session.close().await;

    let (rev, payload_spilled, texts) = stored_append_tool(&sim, thread)
        .await
        .expect("read appended tool");
    assert_eq!(rev, 1, "{spilled}/{fault:?}: exact revision");
    assert_eq!(payload_spilled, spilled, "{spilled}/{fault:?}: spill state");
    assert_eq!(
        texts.concat(),
        format!("{}B", "A".repeat(size)),
        "{spilled}/{fault:?}: content blocks were duplicated or lost: {:?}",
        texts.iter().map(String::len).collect::<Vec<_>>()
    );
    assert_eq!(
        texts.len(),
        2,
        "{spilled}/{fault:?}: the chunk must append once"
    );
    sim.shutdown().await;
}

/// A lost or failed acknowledgement of an additive tool chunk applied to an
/// already-committed tool from an earlier turn replays without duplicating its
/// content or bumping its revision, including when the tool's payload spilled
/// to a blob.
#[tokio::test(flavor = "multi_thread")]
async fn additive_tool_patch_replay_is_idempotent() {
    for spilled in [false, true] {
        for fault in [Fault::Fail, Fault::LoseAck] {
            additive_tool_case(spilled, fault).await;
        }
    }
}

/// Multiple entries inserted in one transaction with deliberately inverted
/// `EntryId` vs insertion order must publish over the watch stream in SQLite
/// `seq` order, matching fresh pagination.
#[tokio::test(flavor = "multi_thread")]
async fn single_transaction_publishes_entries_in_commit_seq_order() {
    let sim = Sim::echo().await;
    let thread = sim.seed_thread("echo").await;
    let run = sim.seed_run(thread, SeedRun::Running, "order").await;
    let session = sim.open_session("echo").await.expect("open the session");
    let session_id = session.id().to_owned();
    let control = session.control();
    let turn = sim
        .bind_running_turn(run)
        .await
        .expect("bind the running turn");
    let attempt = turn.attempt();
    let mut changes = sim.subscribe();

    let first_higher_id = EntryId::from_u128(200);
    let second_lower_id = EntryId::from_u128(100);
    assert!(first_higher_id > second_lower_id);

    let mut tool = ToolCall::new("fallback-call".to_owned());
    tool.title = "Fallback tool".to_owned();
    tool.status = ToolCallStatus::InProgress;
    let batch = OutputBatch {
        entries: vec![
            Output::Entry {
                id: first_higher_id,
                entry: Box::new(TranscriptEntry {
                    key: "t:0".to_owned(),
                    order: 0,
                    body: Body::Tool(Box::new(tool)),
                }),
            },
            Output::Entry {
                id: second_lower_id,
                entry: Box::new(TranscriptEntry {
                    key: "t:1".to_owned(),
                    order: 1,
                    body: Body::Text(Segment {
                        text: "prose after tool".to_owned(),
                        message: "t:1".to_owned(),
                        started_at: None,
                        ended_at: None,
                    }),
                }),
            },
        ],
        snapshot: None,
        accepted: None,
        delivered: None,
    };

    sim.publish_batch(thread, attempt, &session_id, &control, batch, None)
        .await
        .expect("publish single batch");

    let mut watched = Vec::new();
    while let Some(batch) = changes.try_next().expect("read change stream") {
        for sequenced in batch.records {
            if let TestRecord::Thread {
                thread: record_thread,
                change: ThreadChange::Upsert(entries),
            } = sequenced.record
                && record_thread == thread
            {
                watched.extend(entries);
            }
        }
    }
    let watched_ids: Vec<_> = watched.iter().map(|entry| entry.id).collect();
    let watched_seqs: Vec<_> = watched.iter().map(|entry| entry.seq).collect();
    assert_eq!(
        watched_ids,
        vec![first_higher_id, second_lower_id],
        "watch records must publish in SQLite commit seq order, not EntryId order"
    );
    assert!(
        watched_seqs[0] < watched_seqs[1],
        "published seqs must strictly increase: {watched_seqs:?}"
    );

    let page = sim
        .entries(thread, EntryAnchor::Latest, 10)
        .await
        .expect("read fresh entries");
    let fresh_tail: Vec<_> = page
        .entries
        .iter()
        .filter(|entry| entry.id == first_higher_id || entry.id == second_lower_id)
        .map(|entry| entry.id)
        .collect();
    assert_eq!(fresh_tail, watched_ids);
    session.close().await;
    sim.shutdown().await;
}
