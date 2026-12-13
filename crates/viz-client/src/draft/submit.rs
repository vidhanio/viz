//! Keep the editor intact until acceptance. A later edit owns the draft even
//! if the submitted prompt is still in flight in another environment.
use serde::{Deserialize, Serialize};
use viz_protocol::{DraftId, IdempotencyKey, SendInput};

use super::{DraftAttachment, DraftData, DraftEffect, decode, encode};
use crate::{
    Client, Error, SessionId, Submission, SubmissionOutcome, Ticket,
    core::{Core, Effect, Msg, Target},
    job::Reply,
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
    Outcome(Reply<DraftId, SubmissionOutcome>),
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

type Job = crate::job::Job<Frozen>;
type Attempt = crate::job::Job<DraftId>;

/// A submission and its original local files, retained for retries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frozen {
    draft: DraftId,
    request: Submission,
    key: IdempotencyKey,
    files: Vec<DraftAttachment>,
}

impl Frozen {
    fn new(
        core: &Core,
        draft: DraftId,
        data: DraftData,
        launch: Option<&LaunchSettings>,
    ) -> Option<Self> {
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
        Some(Self {
            draft,
            request,
            key: IdempotencyKey::generate(),
            files: data.attachments,
        })
    }

    fn prompt(&self) -> Option<&viz_protocol::Prompt> {
        match &self.request {
            Submission::Launch { launch, .. } => launch.prompt.as_ref(),
            Submission::Send(input) => input.prompt.as_ref(),
        }
    }
}

impl Job {
    const fn attempt(&self) -> Attempt {
        Attempt::new(self.session, self.ticket, self.request.draft)
    }

    /// Execute registration, uploads and the keyed RPC in order.
    pub async fn run(self, client: &Client) -> SubmissionMsg {
        let attempt = self.attempt();
        let frozen = self.request;
        let result = frozen
            .request
            .submit(client, frozen.key, &frozen.files)
            .await;
        SubmissionMsg::Outcome(Reply(attempt, result))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Contents {
    Submitted,
    Edited,
}

/// Frozen request and the only attempt that may settle it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Delivery {
    Saving,
    #[default]
    Restored,
    Attempt(Option<Ticket>),
}

/// A delivery is retried only after its key is durable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingSubmission {
    frozen: Frozen,
    contents: Contents,
    #[serde(skip)]
    delivery: Delivery,
}

impl PendingSubmission {
    pub(super) const fn edited(&mut self) {
        self.contents = Contents::Edited;
    }

    pub(crate) const fn active(&self) -> bool {
        matches!(self.delivery, Delivery::Saving | Delivery::Attempt(Some(_)))
    }

    pub(crate) fn retryable(&self) -> bool {
        !self.active()
            && (matches!(self.frozen.request, Submission::Launch { .. })
                || self.contents == Contents::Submitted)
    }

    pub(super) const fn saving(&self) -> bool {
        matches!(self.delivery, Delivery::Saving)
    }

    pub(super) fn committed(&mut self, sent: &Self) -> bool {
        if self.saving() && self.frozen.key == sent.frozen.key {
            self.delivery = Delivery::Attempt(None);
            return true;
        }
        false
    }

    pub(super) const fn reconnect(&self) -> bool {
        matches!(self.delivery, Delivery::Attempt(_))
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

    pub(super) fn issue(&mut self, session: SessionId, ticket: Ticket) -> Effect {
        self.delivery = Delivery::Attempt(Some(ticket));
        let job = Job::new(session, ticket, self.frozen.clone());
        Effect::Submission(SubmissionEffect::Run(Box::new(job)))
    }
}

impl SubmissionMsg {
    pub(crate) fn apply(self, core: &mut Core) -> Vec<Effect> {
        let Some(session) = core.current_session() else {
            return Vec::new();
        };
        match self {
            Self::Submit(launch) => {
                let mut out = Vec::new();
                if let Some(effect) = Self::submit(core, session, launch.as_deref(), &mut out) {
                    out.push(effect);
                }
                out
            }
            Self::Outcome(reply) => Self::settle(core, session, reply),
        }
    }

    fn submit(
        core: &mut Core,
        session: SessionId,
        launch: Option<&LaunchSettings>,
        out: &mut Vec<Effect>,
    ) -> Option<Effect> {
        let open = core.drafts.open.as_ref()?;
        let draft = open.id;
        let data = core
            .drafts
            .launches
            .rows
            .get(&draft)
            .map(|row| &row.data)
            .or_else(|| core.drafts.local.get(&draft))
            .cloned()
            .unwrap_or_else(|| decode(&open.prompt));
        if !core.can_submit(&data.text, data.attachments.len(), launch) {
            return None;
        }
        if let Some(pending) = core.drafts.submissions.get_mut(&draft) {
            return Some(pending.issue(session, core.drafts.tickets.next()));
        }
        let frozen = Frozen::new(core, draft, data, launch)?;
        let mut pending = PendingSubmission {
            frozen,
            contents: Contents::Submitted,
            delivery: Delivery::Saving,
        };
        if launch.is_some() {
            core.drafts.submissions.insert(draft, pending);
            core.drafts.persist(draft, out);
            return None;
        }
        let effect = pending.issue(session, core.drafts.tickets.next());
        core.drafts.submissions.insert(draft, pending);
        Some(effect)
    }

    fn settle(
        core: &mut Core,
        session: SessionId,
        reply: Reply<DraftId, SubmissionOutcome>,
    ) -> Vec<Effect> {
        let Some(pending) = core.drafts.submissions.get_mut(&reply.0.request) else {
            return Vec::new();
        };
        let Delivery::Attempt(ticket) = pending.delivery else {
            return Vec::new();
        };
        let Some((id, result)) = reply.admit(Some(session), ticket) else {
            return Vec::new();
        };
        if matches!(result, SubmissionOutcome::Unknown) {
            pending.delivery = Delivery::Attempt(None);
            return vec![Effect::Submission(SubmissionEffect::Unknown)];
        }
        let unchanged = pending.contents == Contents::Submitted;
        let launch = matches!(pending.frozen.request, Submission::Launch { .. });
        core.drafts.submissions.remove(&id);
        let mut out = Vec::new();
        if launch && (!unchanged || matches!(result, SubmissionOutcome::Rejected(_))) {
            if core
                .drafts
                .launches
                .rows
                .get(&id)
                .is_some_and(|row| row.data.is_empty())
            {
                core.drafts.clear_launch(id, &mut out);
            } else {
                core.drafts.persist(id, &mut out);
            }
        }
        if let SubmissionOutcome::Rejected(error) = result {
            out.push(Effect::Submission(SubmissionEffect::Failed(error)));
            return out;
        }
        if unchanged {
            if core.drafts.open_id() == Some(id) {
                out.push(Effect::Draft(DraftEffect::Show(DraftData::default())));
            }
            if launch {
                core.drafts.clear_launch(id, &mut out);
            } else {
                let revision = core
                    .workspace()
                    .draft_summary(id)
                    .map(|summary| summary.revision);
                core.drafts.discard_thread(id, revision, &mut out);
            }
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
        job::Reply,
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
            let id = job.request.draft;
            assert_eq!(job.session, self.session);
            if let Some(old) = self.outstanding.get(&id) {
                assert_eq!(old.request.key, job.request.key);
                assert_eq!(old.request.request, job.request.request);
            } else {
                assert!(self.keys.insert(job.request.key.clone()));
                if let Submission::Send(input) = &job.request.request {
                    assert_eq!(DraftId::for_thread(input.thread), id);
                }
                assert_eq!(job.request.prompt().expect("prompt").text, self.text[&id]);
            }
            self.attempts.push(job.attempt());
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
            let first_launch = launch.is_some() && !self.core.retry_launch();
            let mut effects = self
                .core
                .update(Msg::Submission(SubmissionMsg::Submit(launch)));
            if first_launch {
                assert!(
                    !effects.iter().any(|effect| matches!(
                        effect,
                        Effect::Submission(SubmissionEffect::Run(_))
                    ))
                );
            }
            while let Some(effect) = effects.pop() {
                if let Effect::Draft(DraftEffect::Local(job)) = effect {
                    effects.extend(self.core.update(Msg::Draft(Box::new(job.succeed()))));
                } else if let Effect::Submission(SubmissionEffect::Run(job)) = effect {
                    return Some(*job);
                }
            }
            None
        }

        fn submit(&mut self) {
            if let Some(job) = self.issue() {
                assert!(self.core.online().is_some());
                assert!(!self.outstanding.contains_key(&job.request.draft));
                self.record(job);
            }
        }

        fn reply(&mut self, index: usize, action: u8) {
            let attempt = self.attempts[index % self.attempts.len()];
            let id = attempt.request;
            let job = self.outstanding.get(&id);
            let current = self.core.is_current(attempt.session)
                && job.is_some_and(|job| job.attempt() == attempt);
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
                .update(Msg::Submission(SubmissionMsg::Outcome(Reply(
                    attempt, outcome,
                ))));
            let mut admitted = Vec::new();
            for effect in effects {
                if let Effect::Draft(DraftEffect::Local(job)) = effect {
                    admitted.extend(self.core.update(Msg::Draft(Box::new(job.succeed()))));
                } else if !matches!(effect, Effect::Draft(DraftEffect::Cancel(..))) {
                    admitted.push(effect);
                }
            }
            let effects = admitted;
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

                if self.text[&id] == job.request.prompt().expect("prompt").text {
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
