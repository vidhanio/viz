//! Keep the editor intact until acceptance. A later edit owns the draft even
//! if the submitted prompt is still in flight in another environment.
use viz_protocol::{DraftId, IdempotencyKey, SendInput};

use super::{DraftAttachment, DraftData, DraftEffect, decode, encode};
use crate::{
    Client, Error, SessionId, Submission, SubmissionOutcome, Ticket,
    core::{Core, Effect, Msg, Target},
    placement::LaunchSettings,
};

/// Maximum number of characters in a composer prompt.
pub const PROMPT_CHAR_LIMIT: usize = 200_000;

/// Submission input for the active environment.
#[derive(Debug)]
pub enum SubmissionMsg {
    /// Submit the open editor with its launch choices, if any.
    Submit(Option<Box<LaunchSettings>>),
    /// Result of one attempt.
    Outcome(Attempt, SubmissionOutcome),
}

/// Work and feedback for the composer.
#[derive(Debug)]
pub enum SubmissionEffect {
    /// Execute the frozen request.
    Run(Box<Job>),
    /// The server refused the submission.
    Failed(Error),
    /// The request can be retried under its original key.
    Unknown,
}

/// Identifies a single delivery of a logical request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempt {
    draft: DraftId,
    session: SessionId,
    ticket: Ticket,
}

/// One delivery, including the original local files.
#[derive(Debug)]
pub struct Job {
    attempt: Attempt,
    frozen: Frozen,
}

#[derive(Debug, Clone)]
struct Frozen {
    request: Submission,
    key: IdempotencyKey,
    files: Vec<DraftAttachment>,
}

impl Frozen {
    fn prompt(&self) -> Option<&viz_protocol::Prompt> {
        match &self.request {
            Submission::Launch { launch, .. } => launch.prompt.as_ref(),
            Submission::Send(input) => input.prompt.as_ref(),
        }
    }
}

impl Job {
    /// Execute registration, uploads and the keyed RPC in order.
    pub async fn run(self, client: &Client) -> SubmissionMsg {
        let frozen = self.frozen;
        let result = frozen
            .request
            .submit(client, frozen.key, &frozen.files)
            .await;
        SubmissionMsg::Outcome(self.attempt, result)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Contents {
    Submitted,
    Edited,
}

/// Frozen request and the only attempt that may settle it.
#[derive(Debug)]
pub struct PendingSubmission {
    frozen: Frozen,
    contents: Contents,
    active: Option<Attempt>,
}

impl PendingSubmission {
    pub(super) const fn edited(&mut self) {
        self.contents = Contents::Edited;
    }

    pub(crate) const fn active(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn retryable(&self) -> bool {
        self.active.is_none() && self.contents == Contents::Submitted
    }

    pub(super) fn original(&self) -> Option<&viz_protocol::Prompt> {
        match self.contents {
            Contents::Submitted => self.frozen.prompt(),
            Contents::Edited => None,
        }
    }

    pub(super) fn files_changed(&self, data: &DraftData) -> bool {
        self.frozen.files != data.attachments
    }

    pub(super) fn issue(&mut self, draft: DraftId, session: SessionId, ticket: Ticket) -> Effect {
        let attempt = Attempt {
            draft,
            session,
            ticket,
        };
        self.active = Some(attempt);
        Effect::Submission(SubmissionEffect::Run(Box::new(Job {
            attempt,
            frozen: self.frozen.clone(),
        })))
    }
}

impl SubmissionMsg {
    pub(crate) fn apply(self, core: &mut Core) -> Vec<Effect> {
        let Some(session) = core.online().map(|online| online.session) else {
            return Vec::new();
        };
        match self {
            Self::Submit(launch) => Self::submit(core, session, launch.as_deref())
                .into_iter()
                .collect(),
            Self::Outcome(attempt, result) if attempt.session == session => {
                Self::settle(core, attempt, result)
            }
            Self::Outcome(..) => Vec::new(),
        }
    }

    fn submit(
        core: &mut Core,
        session: SessionId,
        launch: Option<&LaunchSettings>,
    ) -> Option<Effect> {
        let open = core.drafts.open.as_ref()?;
        let draft = open.id;
        let data = core
            .drafts
            .local
            .get(&draft)
            .cloned()
            .unwrap_or_else(|| decode(&open.prompt));
        if !core.can_submit(&data.text, data.attachments.len(), launch) {
            return None;
        }
        if let Some(pending) = core.drafts.submissions.get_mut(&draft) {
            return Some(pending.issue(draft, session, core.drafts.tickets.next()));
        }
        let mut prompt = encode(&data);
        for file in &data.attachments {
            if !data.pills.iter().any(|pill| pill.reference.id == file.id) {
                prompt.append_attachment(file.reference());
            }
        }
        let request = match (core.target(), launch) {
            (Target::Thread(thread), None) => Submission::Send(SendInput {
                thread,
                prompt: Some(prompt),
                request_id: None,
            }),
            (Target::Launch(id), Some(settings)) if id == draft => {
                let mut launch = settings.launch(Some(prompt));
                launch.placement.harness = Some(
                    settings
                        .launch_harness(core.catalog().harnesses())?
                        .id
                        .clone(),
                );
                let register = launch
                    .placement
                    .project
                    .as_deref()
                    .is_some_and(|path| core.workspace().project(path).is_none());
                Submission::Launch {
                    launch: Box::new(launch),
                    register,
                }
            }
            _ => return None,
        };
        let frozen = Frozen {
            request,
            key: IdempotencyKey::generate(),
            files: data.attachments,
        };
        let mut pending = PendingSubmission {
            frozen,
            contents: Contents::Submitted,
            active: None,
        };
        let effect = pending.issue(draft, session, core.drafts.tickets.next());
        core.drafts.submissions.insert(draft, pending);
        Some(effect)
    }

    fn settle(core: &mut Core, attempt: Attempt, result: SubmissionOutcome) -> Vec<Effect> {
        let id = attempt.draft;
        let Some(pending) = core.drafts.submissions.get_mut(&id) else {
            return Vec::new();
        };
        if pending.active != Some(attempt) {
            return Vec::new();
        }
        if matches!(result, SubmissionOutcome::Unknown) {
            pending.active = None;
            return vec![Effect::Submission(SubmissionEffect::Unknown)];
        }
        let unchanged = pending.contents == Contents::Submitted;
        core.drafts.submissions.remove(&id);
        if let SubmissionOutcome::Rejected(error) = result {
            return vec![Effect::Submission(SubmissionEffect::Failed(error))];
        }
        let mut out = Vec::new();
        if unchanged {
            if core.drafts.open_id() == Some(id) {
                out.push(Effect::Draft(DraftEffect::Show(DraftData::default())));
            }
            out.extend(core.fold(Msg::Draft(Box::new(super::DraftMsg::Discard(id)))));
        }
        if let SubmissionOutcome::Created(created) = result
            && core.target() == Target::Launch(id)
        {
            out.extend(core.fold(Msg::Open(created.thread)));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use proptest::prelude::*;
    use viz_protocol::{Launched, RunId, Sent, ThreadId};

    use super::*;
    use crate::{
        SessionEvent,
        commands::Surface,
        core::tests::{checkouts, disconnect},
        draft::{DraftData, DraftMsg, Edit},
        placement::tests::harness,
    };

    #[derive(Default)]
    struct Simulation {
        core: Core,
        session: SessionId,
        text: BTreeMap<DraftId, String>,
        outstanding: BTreeMap<DraftId, Job>,
        attempts: Vec<Attempt>,
        keys: HashSet<IdempotencyKey>,
    }

    impl Simulation {
        fn connect(&mut self) {
            self.session.0 += 1;
            let mut event = checkouts(self.session);
            if let SessionEvent::Connected { harnesses, .. } = &mut event {
                harnesses.push(harness("runner".into()));
            }
            let effects = self.core.update(Msg::Session(Box::new(event)));
            let count = self.attempts.len();
            for effect in effects {
                if let Effect::Submission(SubmissionEffect::Run(job)) = effect {
                    self.record(*job);
                }
            }
            assert_eq!(self.attempts.len() - count, self.outstanding.len());
        }

        fn record(&mut self, job: Job) {
            let id = job.attempt.draft;
            assert_eq!(job.attempt.session, self.session);
            if let Some(old) = self.outstanding.get(&id) {
                assert_eq!(old.frozen.key, job.frozen.key);
                assert_eq!(old.frozen.request, job.frozen.request);
            } else {
                assert!(self.keys.insert(job.frozen.key.clone()));
                if let Submission::Send(input) = &job.frozen.request {
                    assert_eq!(DraftId::for_thread(input.thread), id);
                }
                assert_eq!(job.frozen.prompt().expect("prompt").text, self.text[&id]);
            }
            self.attempts.push(job.attempt);
            self.outstanding.insert(id, job);
        }

        fn visit(&mut self, key: u128) {
            let msg = if key == 1 {
                Msg::Open(ThreadId::from_u128(key))
            } else {
                Msg::Launch(DraftId::from_u128(key))
            };
            drop(self.core.update(msg));
            drop(self.core.update(Msg::Draft(Box::new(DraftMsg::Present))));
        }

        fn edit(&mut self, step: usize) {
            let Some(id) = self.core.drafts.open_id() else {
                return;
            };
            let text = format!("{id} edit {step}");
            self.text.insert(id, text.clone());
            let edit = Edit {
                data: DraftData {
                    text,
                    ..DraftData::default()
                },
                launch: self.core.thread().is_none().then(Box::default),
                now: 0,
                surface: Surface::DesktopSlash,
            };
            drop(self.core.update(Msg::Draft(Box::new(DraftMsg::Edit(edit)))));
        }

        fn issue(&mut self) -> Option<Job> {
            let launch = self.core.thread().is_none().then(Box::default);
            for effect in self
                .core
                .update(Msg::Submission(SubmissionMsg::Submit(launch)))
            {
                if let Effect::Submission(SubmissionEffect::Run(job)) = effect {
                    return Some(*job);
                }
            }
            None
        }

        fn submit(&mut self) {
            if let Some(job) = self.issue() {
                assert!(self.core.online().is_some());
                assert!(!self.outstanding.contains_key(&job.attempt.draft));
                self.record(job);
            }
        }

        fn reply(&mut self, index: usize, action: u8) {
            let attempt = self.attempts[index % self.attempts.len()];
            let id = attempt.draft;
            let job = self.outstanding.get(&id);
            let current = self.core.is_current(attempt.session)
                && job.is_some_and(|job| job.attempt == attempt);
            let mut target = self.core.target();
            let thread = ThreadId::from_u128(1);
            let outcome = match action {
                6 => SubmissionOutcome::Unknown,
                7 => SubmissionOutcome::Rejected(Error::Closed("refused".into())),
                _ if id == DraftId::from_u128(1) => {
                    SubmissionOutcome::Sent(Sent { run: RunId::new() })
                }
                _ => SubmissionOutcome::Created(Launched { thread, run: None }),
            };
            let effects = self
                .core
                .update(Msg::Submission(SubmissionMsg::Outcome(attempt, outcome)));
            if !current {
                assert!(effects.is_empty());
            } else if action == 7 {
                self.outstanding.remove(&id);
                assert!(matches!(
                    effects.as_slice(),
                    [Effect::Submission(SubmissionEffect::Failed(_))]
                ));
            } else if action != 6 {
                let job = self.outstanding.remove(&id).expect("active");

                if self.text[&id] == job.frozen.prompt().expect("prompt").text {
                    self.text.remove(&id);
                }
                if target == Target::Launch(id) {
                    target = Target::Thread(thread);
                    drop(self.core.update(Msg::Draft(Box::new(DraftMsg::Present))));
                }
            }
            assert_eq!(self.core.target(), target);
            if current && action == 6 {
                if self.core.drafts.open_id() == Some(id)
                    && index.is_multiple_of(2)
                    && let Some(job) = self.issue()
                {
                    self.record(job);
                    return;
                }
                self.connect();
            }
        }
    }

    proptest! {
        #[test]
        fn submissions_survive_edits_and_reconnects(
            steps in prop::collection::vec((0..10u8, 0..24usize), 1..70),
        ) {
            let mut sim = Simulation::default();
            sim.connect();
            for key in 1..=3 {
                sim.visit(key);
                sim.edit(0);
                sim.submit();
            }
            assert_eq!(sim.attempts.len(), 3);
            for (step, (action, index)) in steps.into_iter().enumerate() {
                match action {
                    0 | 1 => sim.visit((index % 3 + 1) as u128),
                    2 => sim.edit(step + 1),
                    3 => sim.submit(),
                    4 => {
                        let online = sim.core.online().map(|online| online.session);
                        disconnect(&mut sim.core, online);
                    }
                    5 => sim.connect(),
                    _ => sim.reply(index, action),
                }
                if let Some(open) = &sim.core.drafts.open {
                    assert_eq!(open.prompt.text, sim.text.get(&open.id).cloned().unwrap_or_default());
                }
            }
        }
    }
}
