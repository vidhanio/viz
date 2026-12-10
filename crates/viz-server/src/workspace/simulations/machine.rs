//! The queue, steering and stop state machine under generated input.
//!
//! One thread runs on the real echo harness under the real supervisor.
//! Generated steps send prompts (some hold the harness until released), repeat
//! a send under its key, stop with every scope, release held prompts, and
//! restart the server. A model records what each committed reply promised:
//! the run a key accepted, and the runs a stop found running. After every step
//! the folded records agree with a fresh baseline. Once everything drains:
//!
//! - a stop that found its run running ended it cancelled, whatever the harness
//!   did after (stop wins in commit order);
//! - every accepted text is in exactly one place, the transcript or the
//!   thread's draft, and the harness ran it at most once, and only from the
//!   transcript (no lost or repeated input);
//! - no settled run still has a pending question.

use std::{collections::BTreeSet, fs, path::Path};

use proptest::prelude::*;
use viz_protocol::{
    DraftId, IdempotencyKey, Prompt, RunId, RunStatus, SendInput, StopScope, StopThread, ThreadId,
    WaitEnd, WaitUntil,
};

use super::{RUN_TIMEOUT, Sim};
use crate::{
    rpc::{CallCtx, Principal},
    workspace::{StoredId as _, threads},
};

#[derive(Debug, Clone)]
enum Step {
    Act(Action),
    Restart,
}

#[derive(Debug, Clone)]
enum Action {
    /// Sends a new text, steering a busy thread. A held text blocks the
    /// harness until released and ignores cancellation meanwhile.
    Send {
        hold: bool,
    },
    /// Sends the latest text again under its key.
    Resend,
    Stop(Scope),
    /// Releases every held text so far.
    Release,
}

#[derive(Debug, Clone, Copy)]
enum Scope {
    Turn,
    All,
    /// The run the latest send queued.
    Latest,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => any::<bool>().prop_map(|hold| Step::Act(Action::Send { hold })),
        1 => Just(Step::Act(Action::Resend)),
        1 => Just(Step::Act(Action::Stop(Scope::Turn))),
        1 => Just(Step::Act(Action::Stop(Scope::All))),
        1 => Just(Step::Act(Action::Stop(Scope::Latest))),
        2 => Just(Step::Act(Action::Release)),
        1 => Just(Step::Restart),
    ]
}

/// One accepted send.
struct Accepted {
    input: SendInput,
    token: String,
    run: RunId,
}

/// What committed replies promised.
#[derive(Default)]
struct Model {
    accepted: Vec<Accepted>,
    /// Runs a stop found running: each must end cancelled.
    stopped_running: BTreeSet<RunId>,
}

/// The echo harness holds until the path after `hold ` exists.
const HOLD: &str = "hold ";

/// Releases every held prompt the thread was ever sent. Steering merges
/// later text into a queued prompt, so each path is read from the prompt as
/// stored.
async fn release(sim: &Sim, thread: ThreadId) {
    let prompts = sim
        .ws
        .db
        .read(async move |db| {
            let thread_key = thread.stored();
            Ok(
                sqlx::query_scalar!("SELECT prompt_text FROM runs WHERE thread = ?1", thread_key)
                    .fetch_all(&mut *db)
                    .await?,
            )
        })
        .await
        .expect("read the prompts");
    for prompt in prompts {
        // A merged prompt's path may run on into another held path, so its
        // directories may not exist yet.
        if let Some(path) = prompt.strip_prefix(HOLD).map(Path::new) {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("make a hold's directories");
            }
            fs::write(path, "").expect("release a hold");
        }
    }
}

async fn apply(sim: &Sim, thread: ThreadId, model: &mut Model, action: Action) {
    let ctx = CallCtx::operator(Principal::Local);
    match action {
        Action::Send { hold } => {
            let token = format!("<t{}>", model.accepted.len());
            // A held prompt is only its path, so the path carries the token.
            let text = if hold {
                let path = sim.dir.path().join(format!("hold-{token}"));
                format!("{HOLD}{}", path.display())
            } else {
                token.clone()
            };
            let input = SendInput {
                thread,
                prompt: Some(Prompt::new(text)),
                request_id: Some(IdempotencyKey::generate()),
            };
            let sent = sim.ws.send(&ctx, input.clone()).await.expect("send");
            model.accepted.push(Accepted {
                input,
                token,
                run: sent.run,
            });
        }
        Action::Resend => {
            let Some(latest) = model.accepted.last() else {
                return;
            };
            let sent = sim
                .ws
                .send(&ctx, latest.input.clone())
                .await
                .expect("resend");
            assert_eq!(sent.run, latest.run, "a key accepted a second run");
        }
        Action::Stop(scope) => {
            let scope = match scope {
                Scope::Turn => StopScope::Turn,
                Scope::All => StopScope::All,
                Scope::Latest => match model.accepted.last() {
                    Some(latest) => StopScope::Run { run: latest.run },
                    None => return,
                },
            };
            let stopped = sim
                .ws
                .stop(StopThread { thread, scope })
                .await
                .expect("stop");
            if let (Some(run), Some(state)) = (stopped.run, stopped.state)
                && state.status() == RunStatus::Running
            {
                model.stopped_running.insert(run);
            }
        }
        Action::Release => release(sim, thread).await,
    }
}

/// What a drained thread holds.
struct Outcome {
    /// Every run's id and final status.
    runs: Vec<(RunId, String)>,
    /// The prompt text of every run that reached the transcript.
    transcript: String,
    pending_questions: i64,
}

async fn outcome(sim: &Sim, thread: ThreadId) -> Outcome {
    sim.ws
        .db
        .read(async move |db| {
            let thread_key = thread.stored();
            let rows = sqlx::query!(
                "SELECT id, status, prompt_text, prompt_entry IS NOT NULL AS \"recorded!: bool\"
                 FROM runs WHERE thread = ?1",
                thread_key
            )
            .fetch_all(&mut *db)
            .await?;
            let pending = sqlx::query_scalar!(
                "SELECT count(*) FROM run_requests WHERE thread = ?1 AND state_kind = 'pending'",
                thread_key
            )
            .fetch_one(&mut *db)
            .await?;
            let mut runs = Vec::with_capacity(rows.len());
            let mut transcript = String::new();
            for row in rows {
                runs.push((RunId::from_stored(&row.id)?, row.status));
                if row.recorded {
                    transcript.push_str(&row.prompt_text);
                    transcript.push('\n');
                }
            }
            Ok(Outcome {
                runs,
                transcript,
                pending_questions: pending,
            })
        })
        .await
        .expect("read the outcome")
}

async fn run(steps: Vec<Step>) {
    let sim = Sim::echo().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let (mut sim, supervisor) = sim.restart().await;
    sim.ws.resume(supervisor);
    let mut model = Model::default();
    let mut subscriber = sim.baseline().await;
    for step in steps {
        match step {
            Step::Act(action) => apply(&sim, thread, &mut model, action).await,
            Step::Restart => {
                let (restarted, supervisor) = sim.restart().await;
                sim = restarted;
                subscriber = sim.baseline().await;
                sim.ws.resume(supervisor);
            }
        }
        let fresh = sim.baseline().await;
        subscriber.agrees_with(&fresh).await;
    }
    release(&sim, thread).await;
    let waited = sim
        .ws
        .wait_run(thread, None, WaitUntil::Done, RUN_TIMEOUT)
        .await
        .expect("wait for the thread");
    assert_eq!(waited.end, WaitEnd::Done, "the thread did not drain");

    let outcome = outcome(&sim, thread).await;
    assert_eq!(
        outcome.pending_questions, 0,
        "a drained thread kept a pending question"
    );
    for (run, status) in &outcome.runs {
        if model.stopped_running.contains(run) {
            assert_eq!(status, "cancelled", "run {run} lost to its stop");
        }
    }
    let executed = sim.executed().join("\n");
    let draft = sim
        .ws
        .read_draft(DraftId::for_thread(thread))
        .await
        .expect("read the draft")
        .map(|draft| draft.prompt.text)
        .unwrap_or_default();
    for accepted in &model.accepted {
        let token = &accepted.token;
        let recorded = outcome.transcript.matches(token).count();
        let returned = draft.matches(token).count();
        let ran = executed.matches(token).count();
        assert_eq!(
            recorded + returned,
            1,
            "{token} is in the transcript {recorded} times and the draft {returned} times"
        );
        assert!(ran <= recorded, "{token} ran {ran} times");
    }
    let fresh = sim.baseline().await;
    subscriber.agrees_with(&fresh).await;
    sim.ws.shutdown().await;
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Generated sends, steers, stops, releases and restarts keep their
    /// promises once everything drains.
    #[test]
    fn queue_steer_and_stop_keep_their_promises(
        steps in proptest::collection::vec(step(), 1..12),
    ) {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(run(steps));
    }
}
