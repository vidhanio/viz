//! The queue, steering and stop state machine under generated input.
//!
//! One thread runs on the real echo harness under the real supervisor.
//! Generated steps send prompts (some hold the harness until released), repeat
//! a send under its key, switch the model, relaunch under a harness (a new
//! session, seeded with the thread's history), stop with every scope, release
//! held prompts, and restart the server. `Promises` records what each committed
//! reply promised: the run a key accepted, the model its input was sent under,
//! and the runs a stop found running. After every step the folded records agree
//! with a fresh baseline. Once everything drains:
//!
//! - a stop that found its run running ended it cancelled, whatever the harness
//!   did after (stop wins in commit order);
//! - every accepted text is in exactly one place, the transcript or the
//!   thread's draft, and the harness ran it at most once, and only from the
//!   transcript (no lost or repeated input);
//! - no settled run still has a pending question;
//! - every native session after the first, whether a relaunch or a restart
//!   opened it, ran its first prompt with the thread's history (no session
//!   starts without context);
//! - every run started with the model of the last switch or relaunch accepted
//!   before its input (a switch waits for earlier input, and later input waits
//!   for it); a model switch behind a pending relaunch is refused.

use std::{collections::BTreeSet, fs, path::Path};

use proptest::prelude::*;
use viz_protocol::{
    DraftId, IdempotencyKey, OptionChange, OptionValue, Prompt, RunId, RunStatus, SendInput,
    StopScope, StopThread, ThreadId, WaitEnd, WaitUntil,
};

use super::{RUN_TIMEOUT, Sim};
use crate::{
    error::Error,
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
    /// Switches the model, to `deep` or back to `echo`.
    Switch {
        deep: bool,
    },
    /// Relaunches under `relay` or back under `echo`, with the `deep` model
    /// or the harness's own.
    Relaunch {
        relay: bool,
        deep: bool,
    },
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
        2 => any::<bool>().prop_map(|deep| Step::Act(Action::Switch { deep })),
        1 => any::<(bool, bool)>().prop_map(|(relay, deep)| Step::Act(Action::Relaunch { relay, deep })),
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
    /// The model label of the last switch accepted before it.
    model: Option<&'static str>,
}

/// What committed replies promised.
#[derive(Default)]
struct Promises {
    accepted: Vec<Accepted>,
    /// Runs a stop found running: each must end cancelled.
    stopped_running: BTreeSet<RunId>,
    /// The model label the last accepted switch or relaunch selects.
    model: Option<&'static str>,
    /// Whether a relaunch was accepted, so a model switch may meet one still
    /// pending.
    relaunched: bool,
}

fn model_change(deep: bool) -> OptionChange {
    OptionChange {
        option: "model".to_owned(),
        value: OptionValue::Select(if deep { "deep" } else { "echo" }.to_owned()),
    }
}

fn model_label(deep: bool) -> &'static str {
    if deep { "Deep" } else { "Echo" }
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

async fn apply(sim: &Sim, thread: ThreadId, promises: &mut Promises, action: Action) {
    let ctx = CallCtx::operator(Principal::Local);
    match action {
        Action::Send { hold } => {
            let token = format!("<t{}>", promises.accepted.len());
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
            promises.accepted.push(Accepted {
                input,
                token,
                run: sent.run,
                model: promises.model,
            });
        }
        Action::Resend => {
            let Some(latest) = promises.accepted.last() else {
                return;
            };
            let sent = sim
                .ws
                .send(&ctx, latest.input.clone())
                .await
                .expect("resend");
            assert_eq!(sent.run, latest.run, "a key accepted a second run");
        }
        Action::Switch { deep } => {
            let model = model_change(deep);
            match sim.ws.configure(thread, None, vec![model]).await {
                Ok(()) => promises.model = Some(model_label(deep)),
                // A model switch waits out a pending relaunch.
                Err(Error::Invalid(_)) if promises.relaunched => {}
                Err(error) => panic!("switch the model: {error}"),
            }
        }
        Action::Relaunch { relay, deep } => {
            let harness = if relay { "relay" } else { "echo" };
            let changes = if deep {
                vec![model_change(true)]
            } else {
                Vec::new()
            };
            sim.ws
                .configure(thread, Some(harness.to_owned()), changes)
                .await
                .expect("relaunch under a harness");
            // Without a change, the harness launches with its own model.
            promises.model = Some(model_label(deep));
            promises.relaunched = true;
        }
        Action::Stop(scope) => {
            let scope = match scope {
                Scope::Turn => StopScope::Turn,
                Scope::All => StopScope::All,
                Scope::Latest => match promises.accepted.last() {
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
                promises.stopped_running.insert(run);
            }
        }
        Action::Release => release(sim, thread).await,
    }
}

/// One run as stored once the thread drains.
struct StoredRun {
    id: RunId,
    status: String,
    /// The model it started with.
    model: Option<String>,
}

/// What a drained thread holds.
struct Outcome {
    runs: Vec<StoredRun>,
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
                "SELECT id, status, model, prompt_text,
                    prompt_entry IS NOT NULL AS \"recorded!: bool\"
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
                runs.push(StoredRun {
                    id: RunId::from_stored(&row.id)?,
                    status: row.status,
                    model: row.model,
                });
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

/// `prompt` without the seeds a new session's prompts carry: a seed quotes
/// earlier turns as context, which runs nothing. The echo harness echoes
/// whole prompts, so a quoted turn can hold a seed too.
fn without_seed(prompt: &str) -> String {
    const OPEN: &str = "<context>";
    const CLOSE: &str = "</context>";
    let mut out = String::with_capacity(prompt.len());
    let mut depth = 0_usize;
    let mut rest = prompt;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(OPEN) {
            depth += 1;
            rest = after;
        } else if let Some(after) = rest.strip_prefix(CLOSE) {
            depth = depth.saturating_sub(1);
            rest = after;
        } else {
            let mut letters = rest.chars();
            if let Some(letter) = letters.next()
                && depth == 0
            {
                out.push(letter);
            }
            rest = letters.as_str();
        }
    }
    out
}

async fn run(steps: Vec<Step>) {
    let sim = Sim::echo().await;
    let thread = sim
        .seed_thread("echo", threads::SavedSession::default())
        .await;
    let (mut sim, supervisor) = sim.restart().await;
    sim.ws.resume(supervisor);
    // A switch is checked against the options the session reports.
    let warmup = SendInput {
        thread,
        prompt: Some(Prompt::new("warmup")),
        request_id: None,
    };
    sim.ws
        .send(&CallCtx::operator(Principal::Local), warmup)
        .await
        .expect("send the warmup");
    sim.settle(thread).await;
    let mut promises = Promises::default();
    let mut subscriber = sim.baseline().await;
    for step in steps {
        match step {
            Step::Act(action) => apply(&sim, thread, &mut promises, action).await,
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
    for run in &outcome.runs {
        if promises.stopped_running.contains(&run.id) {
            assert_eq!(run.status, "cancelled", "run {} lost to its stop", run.id);
        }
    }
    for accepted in &promises.accepted {
        let started = outcome
            .runs
            .iter()
            .find(|run| run.id == accepted.run)
            .and_then(|run| run.model.as_deref());
        if let (Some(expected), Some(started)) = (accepted.model, started) {
            assert_eq!(
                started, expected,
                "{} started under {started}, not the switch before it",
                accepted.token
            );
        }
    }
    let executions = sim.executions();
    let mut sessions = BTreeSet::new();
    for (index, execution) in executions.iter().enumerate() {
        if sessions.insert(execution.session.as_str()) && index > 0 {
            assert!(
                execution.prompt.starts_with("<context>"),
                "session {} started without the thread's history: {:?}",
                execution.session,
                execution.prompt
            );
        }
    }
    let executed = executions
        .iter()
        .map(|execution| without_seed(&execution.prompt))
        .collect::<Vec<_>>()
        .join("\n");
    let draft = sim
        .ws
        .read_draft(DraftId::for_thread(thread))
        .await
        .expect("read the draft")
        .map(|draft| draft.prompt.text)
        .unwrap_or_default();
    for accepted in &promises.accepted {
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
