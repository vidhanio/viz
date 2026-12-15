//! Launch catalogs, live configuration and checkout menus.
use viz_protocol::{
    BranchList, ConfigureThread, Harness, HarnessOptions, ListBranches, ListWorktrees, MoveThread,
    OptionChange, OptionControl, OptionRole, ThreadId, Worktree, WorktreeTarget,
};

use crate::{Client, Error, SessionId, Ticket, placement::LaunchSettings};

/// A picker action. Only launch settings can switch harnesses.
#[derive(Debug, Clone)]
pub enum Request {
    /// Discover one model's thinking levels.
    Levels(HarnessOptions),
    /// Apply a bundle of live option changes.
    Configure(ThreadId, Vec<OptionChange>, Option<HarnessOptions>),
    /// Move a live thread.
    Move(ThreadId, WorktreeTarget),
    /// Load checkout choices for a project.
    Choices(String, Choices),
}

/// How much of the checkout menu the view needs.
#[derive(Debug, Clone)]
pub enum Choices {
    /// All worktrees.
    Worktrees,
    /// All branches.
    Branches,
    /// Both full lists.
    Both,
    /// One filtered branch page.
    Page(String, Option<usize>),
}

type Job = crate::job::Job<Request>;
/// A completed request awaiting admission.
pub type Reply = crate::job::Reply<Request, crate::Result<Data>>;

#[derive(Debug)]
/// Catalog data returned by the harness or checkout service.
pub enum Data {
    /// Resolved thinking levels.
    Levels(Harness),
    /// Branch and worktree choices.
    Choices(Option<BranchList>, Vec<Worktree>),
    /// Completed configuration or move.
    Done,
}

/// Work to perform or a result for the current picker.
#[derive(Debug)]
pub enum CatalogEffect {
    /// Execute on the session client.
    Run(Job),
    /// Checkout results in response to the indicated menu request.
    Choices(String, Choices, Option<BranchList>, Vec<Worktree>),
    /// An admitted request failed.
    Failed(Request, Error),
}

/// Display a picker failure, keeping the offline notice brief.
#[must_use]
pub fn report(error: &Error) -> String {
    if let Error::Closed(reason) = error
        && reason.as_ref() == "Offline"
    {
        return reason.to_string();
    }
    crate::report(error)
}

impl Job {
    /// Perform the RPC outside Core.
    pub async fn run(self, client: Client) -> Reply {
        let result = self.request.fetch(&client).await;
        crate::job::Reply(self, result)
    }
}

impl Request {
    async fn fetch(&self, client: &Client) -> Result<Data, Error> {
        match self {
            Self::Levels(params) => Ok(Data::Levels(client.request(params).await?.harness)),
            Self::Configure(thread, changes, _) => {
                client
                    .request(&ConfigureThread {
                        thread: *thread,
                        harness: None,
                        changes: changes.clone(),
                    })
                    .await?;
                Ok(Data::Done)
            }
            Self::Move(thread, worktree) => {
                client
                    .request(&MoveThread {
                        thread: *thread,
                        worktree: worktree.clone(),
                    })
                    .await?;
                Ok(Data::Done)
            }
            Self::Choices(project, choices) => choices.fetch(client, project.clone()).await,
        }
    }
}

impl Choices {
    async fn fetch(&self, client: &Client, project: String) -> Result<Data, Error> {
        let branches = if matches!(self, Self::Worktrees) {
            None
        } else {
            let mut params = ListBranches {
                project: project.clone(),
                query: None,
                offset: None,
                limit: Some(200),
            };
            if let Self::Page(query, offset) = self {
                params.query = Some(query.clone());
                params.offset = *offset;
                params.limit = Some(50);
            }
            let mut list = client.request(&params).await?;
            if matches!(self, Self::Branches | Self::Both) {
                while let Some(next) = list.next {
                    params.offset = Some(next);
                    let page = client.request(&params).await?;
                    list.branches.extend(page.branches);
                    list.next = page.next;
                }
            }
            Some(list)
        };
        let trees = if matches!(self, Self::Worktrees | Self::Both) {
            client.request(&ListWorktrees { project }).await?.worktrees
        } else {
            Vec::new()
        };
        Ok(Data::Choices(branches, trees))
    }
}

/// Outstanding reads are replaced synchronously when Core emits a job.
#[derive(Debug, Default)]
pub struct Catalog {
    harnesses: Vec<Harness>,
    tickets: Ticket,
    probe: Option<Job>,
    configuring: Option<Job>,
    choices: Option<Job>,
    page: Option<Job>,
    moving: Option<Job>,
}

impl From<Vec<Harness>> for Catalog {
    fn from(harnesses: Vec<Harness>) -> Self {
        Self {
            harnesses,
            ..Self::default()
        }
    }
}

/// Adds the thinking profile a probe learned for `model` when the current
/// harness does not have one yet, keeping the rest of the catalog current.
fn merge_model_profile(current: &mut Harness, probed: &Harness, model: &str) {
    let Some(OptionControl::Select {
        choices: probed_choices,
        ..
    }) = probed
        .options
        .iter()
        .find(|option| option.role() == OptionRole::Model)
        .map(|option| &option.control)
    else {
        return;
    };
    let Some(thinking) = probed_choices
        .iter()
        .find(|choice| choice.value == model)
        .and_then(|choice| choice.thinking.as_ref())
    else {
        return;
    };
    let Some(OptionControl::Select { choices, .. }) = current
        .options
        .iter_mut()
        .find(|option| option.role() == OptionRole::Model)
        .map(|option| &mut option.control)
    else {
        return;
    };
    if let Some(choice) = choices.iter_mut().find(|choice| choice.value == model)
        && choice.thinking.is_none()
    {
        choice.thinking = Some(thinking.clone());
    }
}

impl Catalog {
    /// Harnesses advertised by this session.
    #[must_use]
    pub fn harnesses(&self) -> &[Harness] {
        &self.harnesses
    }

    /// Replaces the harness catalog with the server's latest list.
    pub(crate) fn replace_harnesses(&mut self, harnesses: Vec<Harness>) {
        self.harnesses = harnesses;
    }

    /// Whether this picker row is awaiting model-specific settings.
    #[must_use]
    pub fn loading(&self, harness: &str, model: &str) -> bool {
        [&self.probe, &self.configuring].into_iter().flatten().any(|job| matches!(&job.request,
            Request::Levels(key) | Request::Configure(_, _, Some(key)) if key.harness == harness && key.model == model))
    }

    /// Whether a filtered page is pending.
    #[must_use]
    pub const fn paging(&self) -> bool {
        self.page.is_some()
    }

    /// Whether a thread move is pending.
    #[must_use]
    pub const fn moving(&self) -> bool {
        self.moving.is_some()
    }

    /// Request only levels absent from the selected harness and not already in
    /// flight.
    #[must_use]
    pub fn levels(&self, settings: &LaunchSettings) -> Option<Request> {
        let harness = settings.launch_harness(&self.harnesses)?;
        let model = settings.unseen_levels(harness)?;
        let params = HarnessOptions {
            harness: harness.id.clone(),
            model: model.to_owned(),
        };
        (!self.loading(&params.harness, &params.model)).then_some(Request::Levels(params))
    }

    pub(crate) fn reset_selection(&mut self) {
        self.configuring = None;
        self.choices = None;
        self.page = None;
        self.moving = None;
    }

    const fn slot(&mut self, request: &Request) -> &mut Option<Job> {
        match request {
            Request::Levels(_) => &mut self.probe,
            Request::Choices(_, Choices::Page(..)) => &mut self.page,
            Request::Choices(..) => &mut self.choices,
            Request::Move(..) => &mut self.moving,
            Request::Configure(..) => &mut self.configuring,
        }
    }

    pub(crate) fn start(&mut self, session: SessionId, request: Request) -> CatalogEffect {
        let job = Job::new(session, self.tickets.next(), request);
        *self.slot(&job.request) = Some(job.clone());
        CatalogEffect::Run(job)
    }

    pub(crate) fn finish(
        &mut self,
        session: Option<SessionId>,
        reply: Reply,
        project: Option<&str>,
    ) -> Option<CatalogEffect> {
        let slot = self.slot(&reply.0.request);
        let (request, result) = reply.admit(session, slot.as_ref().map(|job| job.ticket))?;
        *slot = None;
        if let Request::Choices(path, _) = &request
            && project != Some(path)
        {
            return None;
        }
        match result {
            Err(error) => Some(CatalogEffect::Failed(request, error)),
            Ok(Data::Levels(entry)) => {
                if let Request::Levels(params) = &request
                    && let Some(current) = self
                        .harnesses
                        .iter_mut()
                        .find(|harness| harness.id == entry.id)
                {
                    merge_model_profile(current, &entry, &params.model);
                }
                None
            }
            Ok(Data::Choices(branches, trees)) => {
                let Request::Choices(path, kind) = request else {
                    return None;
                };
                Some(CatalogEffect::Choices(path, kind, branches, trees))
            }
            Ok(Data::Done) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::{
        SessionEvent,
        core::{Core, Effect, Msg, tests::checkouts},
        placement::{LaunchOverrides, tests::harness},
    };

    proptest! {
        #[test]
        fn catalog_replies_follow_the_latest_request(steps in prop::collection::vec((0..10u8, any::<usize>()), 1..100)) {
            let mut core = Core::default();
            let mut settings = LaunchSettings { model: Some("haiku".into()), ..Default::default() };
            let explicit = LaunchOverrides(settings.clone());
            let mut jobs = Vec::<Job>::new();
            // Index issued jobs independently of Core tickets. Keep completed
            // jobs so any later step can deliver another copy.
            let mut choices = None;
            let mut expected = String::new();
            for (step, (action, key)) in std::iter::once((0, 0)).chain(steps).enumerate() {
                let request = match action {
                    0 => {
                        let mut event = checkouts(SessionId(step as u64 + 1));
                        expected = step.to_string();
                        if let SessionEvent::Connected { harnesses, .. } = &mut event {
                            harnesses.push(harness(expected.clone()));
                        }
                        drop(core.update(Msg::Session(Box::new(event))));
                        choices = None;
                        continue;
                    }
                    1 => {
                        let before = core.thread();
                        drop(core.update(Msg::Open(ThreadId::from_u128(1 + (key % 2) as u128))));
                        if before != core.thread() { choices = None; }
                        continue;
                    }
                    2 | 3 => {
                        let Some(request) = core.catalog().levels(&settings) else { continue; };
                        request
                    }
                    4 => Request::Choices("/1".into(), Choices::Branches),
                    5 => Request::Choices("/1".into(), Choices::Worktrees),
                    _ if !jobs.is_empty() => {
                        let index = key % jobs.len();
                        let job = jobs[index].clone();
                        let name = format!("reply-{index}");
                        let data = match job.request {
                            Request::Levels(_) => Data::Levels(harness(name)),
                            Request::Choices(..) => Data::Choices(None, vec![]),
                            Request::Move(..) | Request::Configure(..) => Data::Done,
                        };
                        let reply = Box::new(crate::job::Reply(job, Ok(data)));
                        let effects = core.update(Msg::CatalogReply(reply, Some("/1".into())));
                        let applied = matches!(effects.as_slice(), [Effect::Catalog(CatalogEffect::Choices(..))]);
                        prop_assert_eq!(applied, choices == Some(index));
                        if applied { choices = None; }
                        prop_assert_eq!(&core.catalog().harnesses()[0].name, &expected);
                        let mut saved = settings.clone();
                        saved.model = Some(expected.clone());
                        explicit.apply(&mut settings, saved);
                        prop_assert_eq!(settings.model.as_deref(), Some("haiku"));
                        continue;
                    }
                    _ => continue,
                };
                if matches!(request, Request::Choices(..)) {
                    choices = Some(jobs.len());
                }
                let effects = core.update(Msg::Catalog(request));
                let [Effect::Catalog(CatalogEffect::Run(job))] = effects.as_slice() else {
                    return Err(TestCaseError::fail("missing catalog job"));
                };
                jobs.push(job.clone());
            }
        }
    }
}
