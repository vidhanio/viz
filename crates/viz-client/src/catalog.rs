//! Launch catalogs, live configuration and checkout menus.
use viz_protocol::{
    BranchList, ConfigureThread, Harness, HarnessOptions, ListBranches, ListHarnesses,
    ListWorktrees, MoveThread, OptionChange, ThreadId, Worktree, WorktreeTarget,
};

use crate::{Client, Error, SessionId, Ticket, placement::LaunchSettings};

/// A picker action. Only launch settings can switch harnesses.
#[derive(Debug, Clone)]
pub enum Request {
    /// Refresh the entire launch catalog.
    List,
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

/// A request bound to the issuing session.
#[derive(Debug, Clone)]
pub struct Job {
    session: SessionId,
    id: Ticket,
    request: Request,
}

/// A completion, including failures, to feed back to Core.
#[derive(Debug)]
pub struct Reply(Job, Result<Data, String>);

#[derive(Debug)]
enum Data {
    List(Vec<Harness>),
    Levels(Harness),
    Choices(Option<BranchList>, Vec<Worktree>),
    Done,
}

/// Work to perform or a result for the current picker.
#[derive(Debug)]
pub enum CatalogEffect {
    /// Execute on the session client.
    Run(Job),
    /// Re-evaluate the launch model against the refreshed list.
    Listed,
    /// Checkout results in response to the indicated menu request.
    Choices(String, Choices, Option<BranchList>, Vec<Worktree>),
    /// An admitted request failed.
    Failed(Request, String),
}

impl Job {
    /// Perform the RPC outside Core.
    pub async fn run(self, client: Client) -> Reply {
        let result = self
            .request
            .fetch(&client)
            .await
            .map_err(|error| crate::report(&error));
        Reply(self, result)
    }

    /// Complete a request that could not be scheduled.
    #[must_use]
    pub fn offline(self) -> Reply {
        Reply(self, Err("Offline".into()))
    }
}

impl Request {
    async fn fetch(&self, client: &Client) -> Result<Data, Error> {
        match self {
            Self::List => Ok(Data::List(
                client.request(&ListHarnesses {}).await?.harnesses,
            )),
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

impl Catalog {
    /// Harnesses advertised by this session.
    #[must_use]
    pub fn harnesses(&self) -> &[Harness] {
        &self.harnesses
    }

    /// Whether this picker row is awaiting model-specific settings.
    #[must_use]
    pub fn loading(&self, harness: &str, model: &str) -> bool {
        [&self.probe, &self.configuring].into_iter().flatten().any(|job| matches!(&job.request,
            Request::Levels(key) | Request::Configure(_, _, Some(key)) if key.harness == harness && key.model == model))
    }

    /// Whether a new launch catalog is pending.
    #[must_use]
    pub fn listing(&self) -> bool {
        matches!(
            self.probe.as_ref().map(|job| &job.request),
            Some(Request::List)
        )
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
        (!self.listing() && !self.loading(&params.harness, &params.model))
            .then_some(Request::Levels(params))
    }

    pub(crate) fn reset_selection(&mut self) {
        self.configuring = None;
        self.choices = None;
        self.page = None;
        self.moving = None;
    }

    const fn slot(&mut self, request: &Request) -> &mut Option<Job> {
        match request {
            Request::List | Request::Levels(_) => &mut self.probe,
            Request::Choices(_, Choices::Page(..)) => &mut self.page,
            Request::Choices(..) => &mut self.choices,
            Request::Move(..) => &mut self.moving,
            Request::Configure(..) => &mut self.configuring,
        }
    }

    pub(crate) fn start(&mut self, session: SessionId, request: Request) -> CatalogEffect {
        let job = Job {
            session,
            id: self.tickets.next(),
            request,
        };
        *self.slot(&job.request) = Some(job.clone());
        CatalogEffect::Run(job)
    }

    pub(crate) fn finish(
        &mut self,
        session: SessionId,
        Reply(job, result): Reply,
        project: Option<&str>,
    ) -> Option<CatalogEffect> {
        if job.session != session {
            return None;
        }
        self.slot(&job.request)
            .take_if(|pending| pending.id == job.id)?;
        if let Request::Choices(path, _) = &job.request
            && project != Some(path)
        {
            return None;
        }
        match result {
            Err(error) => Some(CatalogEffect::Failed(job.request, error)),
            Ok(Data::List(entries)) => {
                self.harnesses = entries;
                Some(CatalogEffect::Listed)
            }
            Ok(Data::Levels(entry)) => {
                let current = self
                    .harnesses
                    .iter_mut()
                    .find(|harness| harness.id == entry.id)?;
                *current = entry;
                None
            }
            Ok(Data::Choices(branches, trees)) => {
                let Request::Choices(path, kind) = job.request else {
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
            let mut probe = None;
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
                        probe = None;
                        choices = None;
                        continue;
                    }
                    1 => {
                        let before = core.thread();
                        drop(core.update(Msg::Open(ThreadId::from_u128(1 + (key % 2) as u128))));
                        if before != core.thread() { choices = None; }
                        continue;
                    }
                    2 => Request::List,
                    3 | 4 => {
                        let Some(request) = core.catalog().levels(&settings) else { continue; };
                        request
                    }
                    5 => Request::Choices("/1".into(), Choices::Branches),
                    6 => Request::Choices("/1".into(), Choices::Worktrees),
                    _ if !jobs.is_empty() => {
                        let index = key % jobs.len();
                        let job = jobs[index].clone();
                        let name = format!("reply-{index}");
                        let data = match job.request {
                            Request::List => Data::List(vec![harness(name.clone())]),
                            Request::Levels(_) => Data::Levels(harness(name.clone())),
                            Request::Choices(..) => Data::Choices(None, vec![]),
                            Request::Move(..) | Request::Configure(..) => Data::Done,
                        };
                        let reply = Box::new(Reply(job, Ok(data)));
                        let effects = core.update(Msg::CatalogReply(reply, Some("/1".into())));
                        if probe == Some(index) {
                            expected = name;
                            probe = None;
                        }
                        let applied = matches!(effects.as_slice(), [Effect::Catalog(CatalogEffect::Choices(..))]);
                        prop_assert_eq!(applied, choices == Some(index));
                        if applied { choices = None; }
                        prop_assert_eq!(&core.catalog().harnesses()[0].name, &expected);
                        let mut saved = settings.draft();
                        saved.placement.model = Some(expected.clone());
                        explicit.apply(&mut settings, saved);
                        prop_assert_eq!(settings.model.as_deref(), Some("haiku"));
                        continue;
                    }
                    _ => continue,
                };
                if matches!(request, Request::Choices(..)) {
                    choices = Some(jobs.len());
                } else {
                    probe = Some(jobs.len());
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
