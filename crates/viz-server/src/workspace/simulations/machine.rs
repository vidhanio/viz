//! The queue, steering and stop state machine under generated input.
//!
//! One thread runs on the real echo harness under the real supervisor.
//! Generated steps send prompts (some hold the harness until released), send
//! one key twice at once, repeat a send under its key, switch the model,
//! relaunch under a harness (a new session, seeded with the thread's
//! history), stop with every scope, release held prompts, and restart the
//! server. A step runs one to three actions at once, so their commits race in
//! the writer and the supervisor. `Promises` records what each committed reply
//! promised: the run a key accepted, the models its input may have been sent
//! under, and the runs a stop found running. After every step the folded
//! records agree with a fresh baseline. Once everything drains:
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
//!   for it), which for input racing a switch is either model; a model switch
//!   behind a pending relaunch is refused.

use std::{collections::BTreeSet, fs, path::Path};

use futures_util::future::join_all;
use proptest::prelude::*;
use viz_protocol::{
    DraftId, IdempotencyKey, OptionChange, OptionValue, Prompt, RunId, RunStatus, SendInput,
    StopScope, StopThread, ThreadId, WaitEnd, WaitUntil,
};

use super::{RUN_TIMEOUT, Sim};
use crate::{
    error::Error,
    rpc::{CallCtx, Principal},
    workspace::{StoredId as _, columns::StoredPrompt, threads},
};

#[derive(Debug, Clone)]
enum Step {
    /// Runs one to three actions at once.
    Act(Vec<Action>),
    Restart,
}

#[derive(Debug, Clone, Copy)]
enum Action {
    /// Sends a new text, steering a busy thread. A held text blocks the
    /// harness until released and ignores cancellation meanwhile.
    Send {
        hold: bool,
    },
    /// Sends a new text twice at once under one key.
    SendTwice,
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

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        4 => any::<bool>().prop_map(|hold| Action::Send { hold }),
        1 => Just(Action::SendTwice),
        1 => Just(Action::Resend),
        2 => any::<bool>().prop_map(|deep| Action::Switch { deep }),
        1 => any::<(bool, bool)>().prop_map(|(relay, deep)| Action::Relaunch { relay, deep }),
        1 => Just(Action::Stop(Scope::Turn)),
        1 => Just(Action::Stop(Scope::All)),
        1 => Just(Action::Stop(Scope::Latest)),
        2 => Just(Action::Release),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => proptest::collection::vec(action(), 1..=1).prop_map(Step::Act),
        4 => proptest::collection::vec(action(), 2..=3).prop_map(Step::Act),
        1 => Just(Step::Restart),
    ]
}

/// One accepted send.
struct Accepted {
    input: SendInput,
    token: String,
    run: RunId,
    /// The model labels its run may start with: the last switch accepted
    /// before it, or one racing it. Empty when no switch was accepted.
    models: BTreeSet<&'static str>,
}

/// What committed replies promised.
#[derive(Default)]
struct Promises {
    accepted: Vec<Accepted>,
    /// Runs a stop found running: each must end cancelled.
    stopped_running: BTreeSet<RunId>,
    /// The model labels the last accepted switch or relaunch may have
    /// selected: one, or several when they raced each other.
    models: BTreeSet<&'static str>,
    /// Whether a relaunch was accepted, so a model switch may meet one still
    /// pending.
    relaunched: bool,
    /// Texts sent so far, numbering each text's token.
    sent: usize,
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
            let rows =
                sqlx::query_scalar!("SELECT prompt_json FROM runs WHERE thread = ?1", thread_key)
                    .fetch_all(&mut *db)
                    .await?;
            rows.into_iter()
                .map(|json| StoredPrompt::decode(&json).map(|prompt| prompt.text))
                .collect::<Result<Vec<_>, Error>>()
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

/// An action with what it takes from earlier replies fixed before it runs,
/// so actions running at once do not see each other's replies.
enum Planned {
    /// Sends `input` `copies` times at once.
    Send {
        input: SendInput,
        token: String,
        copies: usize,
    },
    Resend {
        input: SendInput,
        run: RunId,
    },
    Switch {
        deep: bool,
    },
    Relaunch {
        relay: bool,
        deep: bool,
    },
    Stop(StopScope),
    Release,
}

impl Planned {
    fn new(sim: &Sim, thread: ThreadId, promises: &mut Promises, action: Action) -> Option<Self> {
        Some(match action {
            Action::Send { hold } => Self::send(sim, thread, promises, hold, 1),
            Action::SendTwice => Self::send(sim, thread, promises, false, 2),
            Action::Resend => {
                let latest = promises.accepted.last()?;
                Self::Resend {
                    input: latest.input.clone(),
                    run: latest.run,
                }
            }
            Action::Switch { deep } => Self::Switch { deep },
            Action::Relaunch { relay, deep } => Self::Relaunch { relay, deep },
            Action::Stop(scope) => Self::Stop(match scope {
                Scope::Turn => StopScope::Turn,
                Scope::All => StopScope::All,
                Scope::Latest => StopScope::Run {
                    run: promises.accepted.last()?.run,
                },
            }),
            Action::Release => Self::Release,
        })
    }

    fn send(
        sim: &Sim,
        thread: ThreadId,
        promises: &mut Promises,
        hold: bool,
        copies: usize,
    ) -> Self {
        let token = format!("<t{}>", promises.sent);
        promises.sent += 1;
        // A held prompt is only its path, so the path carries the token.
        let text = if hold {
            let path = sim.dir.path().join(format!("hold-{token}"));
            format!("{HOLD}{}", path.display())
        } else {
            token.clone()
        };
        Self::Send {
            input: SendInput {
                thread,
                prompt: Some(Prompt::new(text)),
                request_id: Some(IdempotencyKey::generate()),
            },
            token,
            copies,
        }
    }

    async fn perform(self, sim: &Sim, thread: ThreadId, relaunching: bool) -> Reply {
        let ctx = CallCtx::operator(Principal::Local);
        match self {
            Self::Send {
                input,
                token,
                copies,
            } => {
                let runs = join_all((0..copies).map(|_| sim.ws.send(&ctx, input.clone()))).await;
                let mut runs = runs.into_iter().map(|sent| sent.expect("send").run);
                let run = runs.next().expect("a send");
                assert!(
                    runs.all(|other| other == run),
                    "one key accepted two runs at once"
                );
                Reply::Sent(Accepted {
                    input,
                    token,
                    run,
                    models: BTreeSet::new(),
                })
            }
            Self::Resend { input, run } => {
                let sent = sim.ws.send(&ctx, input).await.expect("resend");
                assert_eq!(sent.run, run, "a key accepted a second run");
                Reply::Nothing
            }
            Self::Switch { deep } => match sim
                .ws
                .configure(thread, None, vec![model_change(deep)])
                .await
            {
                Ok(()) => Reply::Model(model_label(deep)),
                // A model switch waits out a pending relaunch.
                Err(Error::Invalid(_)) if relaunching => Reply::Nothing,
                Err(error) => panic!("switch the model: {error}"),
            },
            Self::Relaunch { relay, deep } => {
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
                Reply::Relaunched(model_label(deep))
            }
            Self::Stop(scope) => {
                let stopped = sim
                    .ws
                    .stop(StopThread { thread, scope })
                    .await
                    .expect("stop");
                match stopped.run {
                    Some(run) if run.state.status() == RunStatus::Running => {
                        Reply::StoppedRunning(run.id)
                    }
                    Some(_) | None => Reply::Nothing,
                }
            }
            Self::Release => {
                release(sim, thread).await;
                Reply::Nothing
            }
        }
    }
}

/// What one action's committed reply promised.
enum Reply {
    Sent(Accepted),
    /// A model switch was accepted.
    Model(&'static str),
    Relaunched(&'static str),
    StoppedRunning(RunId),
    Nothing,
}

/// Runs `actions` at once and records what their replies promised. Input
/// racing a switch may start under the model before it or the one it
/// selects; switches racing each other leave either selected.
async fn apply(sim: &Sim, thread: ThreadId, promises: &mut Promises, actions: Vec<Action>) {
    let relaunching = promises.relaunched
        || actions
            .iter()
            .any(|action| matches!(action, Action::Relaunch { .. }));
    let planned: Vec<_> = actions
        .into_iter()
        .filter_map(|action| Planned::new(sim, thread, promises, action))
        .collect();
    let replies = join_all(
        planned
            .into_iter()
            .map(|planned| planned.perform(sim, thread, relaunching)),
    )
    .await;
    let mut selected = BTreeSet::new();
    let mut sent = Vec::new();
    for reply in replies {
        match reply {
            Reply::Sent(accepted) => sent.push(accepted),
            Reply::Model(label) => {
                selected.insert(label);
            }
            Reply::Relaunched(label) => {
                selected.insert(label);
                promises.relaunched = true;
            }
            Reply::StoppedRunning(run) => {
                promises.stopped_running.insert(run);
            }
            Reply::Nothing => {}
        }
    }
    for mut accepted in sent {
        // With no switch accepted before, the harness's own model is
        // unnamed, so a racing switch promises nothing either.
        if !promises.models.is_empty() {
            accepted.models = promises.models.union(&selected).copied().collect();
        }
        promises.accepted.push(accepted);
    }
    if !selected.is_empty() {
        promises.models = selected;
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
                "SELECT id, status, model, prompt_json,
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
                    let prompt = StoredPrompt::decode(&row.prompt_json)?;
                    transcript.push_str(&prompt.text);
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
            Step::Act(actions) => apply(&sim, thread, &mut promises, actions).await,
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
        if let Some(started) = started
            && !accepted.models.is_empty()
        {
            assert!(
                accepted.models.contains(started),
                "{} started under {started}, not a switch before or racing it ({:?})",
                accepted.token,
                accepted.models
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
