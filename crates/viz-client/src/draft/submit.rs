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
