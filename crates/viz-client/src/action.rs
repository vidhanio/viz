//! Thread commands and pending questions on the installed watch.
use std::collections::{HashMap, HashSet};

use viz_protocol::{
    AnswerRequest, CancelChild, CancelWork, HarnessRequestId, RequestAnswer, RequestBody,
    RequestBodyView, RequestState, RunRequest, SendInput, StopScope, StopThread, ThreadId,
    WorkItem,
};

use crate::{
    Client, Error, SessionId, Ticket,
    core::{Effect, Msg},
    thread::{Read, Reads},
};

/// A command captures its target before the view can change.
#[derive(Debug, Clone)]
pub enum Action {
    /// Stop the specified work.
    Stop(ThreadId, StopScope),
    /// Resume without a prompt.
    Continue(ThreadId),
    /// Cancel a delegated thread.
    CancelChild(ThreadId),
    /// Cancel one item in the originating thread.
    CancelWork(ThreadId, WorkItem),
    /// Submit the form for a pending request.
    Answer(HarnessRequestId, RequestAnswer),
    /// Retry the visible question body.
    Retry,
}

/// Work for the session adapter or a change to the question UI.
#[derive(Debug)]
pub enum ActionEffect {
    /// Execute once and return the result to Core.
    Run(Job),
    /// Remove the submitted form.
    Answered(HarnessRequestId),
    /// Present a failed operation.
    Failed(&'static str, Error),
    /// Return submitted values to the still-open form.
    Rejected(HarnessRequestId, RequestAnswer),
}

/// A session-bound operation.
#[derive(Debug, Clone)]
pub struct Job {
    session: SessionId,
    operation: Operation,
}

#[derive(Debug, Clone)]
enum Operation {
    Stop(StopThread),
    Continue(SendInput),
    Child(CancelChild),
    Work(CancelWork),
    Body(Read<HarnessRequestId>),
    Answer(Ticket, AnswerRequest),
}

impl Operation {
    const fn description(&self) -> &'static str {
        match self {
            Self::Stop(_) => "stop the thread",
            Self::Continue(_) => "continue the turn",
            Self::Child(_) => "cancel the subagent",
            Self::Work(_) => "cancel the work",
            Self::Answer(..) => "answer the request",
            Self::Body(_) => "load the question",
        }
    }
}

/// The original job and its outcome.
#[derive(Debug)]
pub struct Reply(Job, crate::Result<Option<RequestBody>>);

impl Job {
    /// Execute outside the synchronous fold.
    pub async fn run(self, client: Client) -> Msg {
        let result = self.execute(&client).await;
        Msg::ActionReply(Box::new(Reply(self, result)))
    }

    /// Release the claim when the adapter cannot dispatch it.
    #[must_use]
    pub fn offline(self) -> Msg {
        Msg::ActionReply(Box::new(Reply(self, Err(Error::Closed("Offline".into())))))
    }

    async fn execute(&self, client: &Client) -> crate::Result<Option<RequestBody>> {
        match &self.operation {
            Operation::Stop(params) => {
                client.request(params).await?;
            }
            Operation::Continue(params) => {
                client.request(params).await?;
            }
            Operation::Child(params) => {
                client.request(params).await?;
            }
            Operation::Work(params) => {
                client.request(params).await?;
            }
            Operation::Answer(_, params) => {
                client.request(params).await?;
            }
            Operation::Body(read) => {
                return crate::content::request_body(client, read.watch.thread, read.target)
                    .await
                    .map(Some);
            }
        }
        Ok(None)
    }
}

#[derive(Debug, Default)]
/// Pending requests and answer claims for the active session.
pub struct Questions {
    pending: Vec<RunRequest>,
    /// Acknowledgements can arrive before the watch removes the request.
    accepted: HashSet<HarnessRequestId>,
    pub(crate) loading: Option<Read<HarnessRequestId>>,
    sending: HashMap<HarnessRequestId, Ticket>,
    tickets: Ticket,
}

impl Questions {
    /// Pending forms in display order.
    pub fn pending(&self) -> impl Iterator<Item = &RunRequest> {
        self.pending.iter()
    }

    /// Whether a form is awaiting acknowledgement.
    #[must_use]
    pub fn sending(&self, id: HarnessRequestId) -> bool {
        self.sending.contains_key(&id)
    }

    /// Whether the visible body is being read.
    #[must_use]
    pub const fn loading(&self) -> bool {
        self.loading.is_some()
    }

    /// Install the watched projection, retaining hydrated bodies across state
    /// deltas.
    pub(crate) fn install(&mut self, requests: &[RunRequest]) {
        self.accepted.retain(|id| {
            requests
                .iter()
                .any(|request| request.id == *id && request.state == RequestState::Pending)
        });
        let prior = std::mem::take(&mut self.pending);
        self.pending = requests
            .iter()
            .filter(|request| {
                request.state == RequestState::Pending && !self.accepted.contains(&request.id)
            })
            .map(|request| {
                if request.body.inline().is_none()
                    && let Some(old) = prior.iter().find(|old| old.id == request.id)
                {
                    return old.clone();
                }
                request.clone()
            })
            .collect();
    }

    pub(crate) fn load_question(&mut self, reads: &mut Reads<'_>, effects: &mut Vec<Effect>) {
        let first = self
            .pending
            .first()
            .filter(|request| request.body.inline().is_none())
            .map(|request| (request.thread, request.id));
        if self
            .loading
            .is_some_and(|read| Some((read.watch.thread, read.target)) != first)
        {
            self.loading = None;
        }
        if self.loading.is_none()
            && let Some((thread, id)) = first
            && let Some(read) = reads.begin_read(thread, id)
        {
            self.loading = Some(read);
            effects.push(Effect::Action(ActionEffect::Run(Job {
                session: read.session,
                operation: Operation::Body(read),
            })));
        }
    }

    pub(crate) fn action(
        &mut self,
        action: Action,
        session: Option<SessionId>,
        reads: &mut Reads<'_>,
    ) -> Vec<Effect> {
        let operation = match action {
            Action::Stop(thread, scope) => Operation::Stop(StopThread { thread, scope }),
            Action::Continue(thread) => Operation::Continue(SendInput {
                thread,
                prompt: None,
                request_id: None,
            }),
            Action::CancelChild(thread) => Operation::Child(CancelChild { thread }),
            Action::CancelWork(thread, item) => Operation::Work(CancelWork { thread, item }),
            Action::Retry => {
                self.loading = None;
                let mut effects = Vec::new();
                self.load_question(reads, &mut effects);
                return effects;
            }
            Action::Answer(id, answer) => {
                let Some(thread) = self
                    .pending()
                    .find(|request| request.id == id && request.body.inline().is_some())
                    .map(|request| request.thread)
                else {
                    return Vec::new();
                };
                if self.sending(id) || reads.stream.is_none_or(|(_, watch)| watch.thread != thread)
                {
                    return Vec::new();
                }
                let ticket = self.tickets.next();
                Operation::Answer(
                    ticket,
                    AnswerRequest {
                        thread,
                        request: id,
                        answer,
                        on_behalf_of: None,
                    },
                )
            }
        };
        let Some(session) = session else {
            return vec![Effect::Action(ActionEffect::Failed(
                operation.description(),
                Error::Closed("Offline".into()),
            ))];
        };
        if let Operation::Answer(ticket, params) = &operation {
            self.sending.insert(params.request, *ticket);
        }
        vec![Effect::Action(ActionEffect::Run(Job {
            session,
            operation,
        }))]
    }

    pub(crate) fn action_reply(
        &mut self,
        Reply(job, result): Reply,
        session: Option<SessionId>,
        reads: &mut Reads<'_>,
    ) -> Vec<Effect> {
        if session != Some(job.session) {
            return Vec::new();
        }
        let mut effects = Vec::new();
        let description = job.operation.description();
        match job.operation {
            Operation::Body(read) => {
                if self.loading != Some(read) || !read.current(reads) {
                    return effects;
                }
                self.loading = None;
                if let Ok(Some(body)) = result {
                    if let Some(request) = self
                        .pending
                        .first_mut()
                        .filter(|request| request.id == read.target)
                    {
                        request.body = RequestBodyView::Inline(body);
                    }
                    return effects;
                }
            }
            Operation::Answer(ticket, params) => {
                let id = params.request;
                if self.sending.get(&id) != Some(&ticket) {
                    return effects;
                }
                self.sending.remove(&id);
                if result.is_ok() {
                    if self.pending().any(|request| request.id == id) {
                        self.accepted.insert(id);
                        self.pending.retain(|request| request.id != id);
                    }
                    effects.push(Effect::Action(ActionEffect::Answered(id)));
                    self.load_question(reads, &mut effects);
                } else if self.pending().any(|request| request.id == id) {
                    effects.push(Effect::Action(ActionEffect::Rejected(id, params.answer)));
                }
            }
            Operation::Stop(_)
            | Operation::Continue(_)
            | Operation::Work(_)
            | Operation::Child(_) => {}
        }
        if let Err(error) = result {
            effects.push(Effect::Action(ActionEffect::Failed(description, error)));
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use viz_protocol::{FormValue, RunId, ThreadChange};

    use super::*;
    use crate::{
        Change, SessionEvent, SessionHandle,
        core::{
            Core,
            tests::{disconnect, reply, restore, snapshot},
        },
        session::WatchRequest,
    };

    fn job(effects: Vec<Effect>) -> Job {
        effects
            .into_iter()
            .find_map(|effect| {
                if let Effect::Action(ActionEffect::Run(job)) = effect {
                    Some(job)
                } else {
                    None
                }
            })
            .expect("issued action")
    }

    fn body(job: Job, message: &str) -> Msg {
        let body = RequestBody::Question {
            message: message.into(),
            fields: vec![],
        };
        Msg::ActionReply(Box::new(Reply(job, Ok(Some(body)))))
    }

    proptest! {
        #[test]
        fn questions_follow_the_watch(
            steps in prop::collection::vec((0..4u8, 1u128..5, 0..6u8, ".+"), 2..20),
        ) {
            simulate(steps);
        }
    }

    fn simulate(steps: Vec<(u8, u128, u8, String)>) {
        let thread = ThreadId::from_u128(1);
        let handle = SessionHandle::detached();
        let mut watch = WatchRequest::new(handle.watch_thread(thread), thread);
        let mut core = Core::default();
        let session = SessionId(1);
        let mut late = Vec::new();
        assert!(
            !core
                .update(Msg::Session(Box::new(restore(session, Some(watch)))))
                .is_empty()
        );
        for (transition, key, action, text) in steps {
            let id = HarnessRequestId::from_u128(key);
            let event = projection(&mut core, &handle, &mut watch, transition, key);
            let read = job(core.update(Msg::Session(Box::new(event))));
            assert_eq!(
                core.questions()
                    .pending()
                    .map(|request| request.id)
                    .collect::<Vec<_>>(),
                vec![id]
            );
            for old in &late {
                assert!(core.update(body(Job::clone(old), "late")).is_empty());
            }
            assert!(
                core.questions()
                    .pending()
                    .all(|request| request.body.inline().is_none())
            );
            late.push(read.clone());
            if action == 0 {
                continue;
            }
            if action == 1 {
                assert!(!core.update(read.clone().offline()).is_empty());
            }
            let current = job(core.update(Msg::Action(Action::Retry)));
            assert!(core.update(body(read, "superseded")).is_empty());
            assert!(core.update(body(current.clone(), "current")).is_empty());
            assert!(core.update(body(current, "duplicate")).is_empty());
            assert_eq!(
                core.questions()
                    .pending()
                    .next()
                    .and_then(|request| request.body.inline())
                    .map(RequestBody::message),
                Some("current")
            );
            answer(&mut core, transition, action, key, text);
        }
    }

    fn answer(core: &mut Core, transition: u8, action: u8, key: u128, text: String) {
        let id = HarnessRequestId::from_u128(key);
        let answer = RequestAnswer::Accept {
            fields: [("field".into(), FormValue::Text(text.clone()))].into(),
        };
        let send = || Msg::Action(Action::Answer(id, answer.clone()));
        let submission = job(core.update(send()));
        assert!(core.update(send()).is_empty());
        command(core, action, key, text);
        if transition == 3 {
            assert!(
                !core
                    .update(Msg::ActionReply(Box::new(Reply(submission, Ok(None)))))
                    .is_empty()
            );
            assert!(core.questions().pending().next().is_none());
        } else {
            let effects = core.update(submission.offline());
            let rejected = effects.iter().find_map(|effect| {
                if let Effect::Action(ActionEffect::Rejected(request, value)) = effect {
                    Some((*request, value))
                } else {
                    None
                }
            });
            assert_eq!(rejected, Some((id, &answer)));
            assert_eq!(
                core.questions().pending().next().map(|request| request.id),
                Some(id)
            );
            assert!(!core.questions().sending(id));
        }
    }

    fn projection(
        core: &mut Core,
        handle: &SessionHandle,
        watch: &mut WatchRequest,
        transition: u8,
        key: u128,
    ) -> SessionEvent {
        let thread = watch.thread;
        let mut session = core.online().expect("online").session;
        let id = HarnessRequestId::from_u128(key);
        let request = RunRequest {
            id,
            thread,
            run: RunId::from_u128(key),
            created_at: 0,
            state: RequestState::Pending,
            body: RequestBodyView::Deferred {
                message_preview: String::new(),
            },
        };
        match transition {
            0 => {
                disconnect(core, Some(session));
                session.0 += 1;
                let mut event = restore(session, Some(*watch));
                if let SessionEvent::Connected {
                    thread: Some(ref mut baseline),
                    ..
                } = event
                {
                    baseline.state.state.requests.push(request);
                }
                event
            }
            1 => {
                *watch = WatchRequest::new(handle.watch_thread(thread), thread);
                assert!(core.update(Msg::Issued(*watch)).is_empty());
                let mut event = reply(session, *watch, None, Ok(()));
                if let SessionEvent::Change {
                    change: Change::ThreadSnapshot { ref mut state, .. },
                    ..
                } = event
                {
                    state.state.requests.push(request);
                }
                event
            }
            _ => {
                let state = |state| SessionEvent::Change {
                    session,
                    change: Change::Thread {
                        thread,
                        request: watch.id,
                        change: ThreadChange::State(Box::new(state)),
                    },
                };
                assert!(
                    !core
                        .update(Msg::Session(Box::new(state(snapshot().state))))
                        .is_empty()
                );
                assert!(core.questions().pending().next().is_none());
                let mut next = snapshot().state;
                next.requests.push(request);
                state(next)
            }
        }
    }

    fn command(core: &mut Core, action: u8, key: u128, text: String) {
        let origin = ThreadId::from_u128(key + 1);
        let command = match action {
            1 => Action::Stop(origin, StopScope::All),
            2 => Action::Stop(origin, StopScope::Turn),
            3 => Action::Continue(origin),
            4 => Action::CancelChild(origin),
            _ => Action::CancelWork(origin, WorkItem::Terminal { id: text }),
        };
        let cmd = job(core.update(Msg::Action(command)));
        let target = match &cmd.operation {
            Operation::Stop(params) => {
                assert_eq!(
                    params.scope,
                    if action == 1 {
                        StopScope::All
                    } else {
                        StopScope::Turn
                    }
                );
                params.thread
            }
            Operation::Continue(params) => params.thread,
            Operation::Child(params) => params.thread,
            Operation::Work(params) => params.thread,
            Operation::Answer(..) | Operation::Body(_) => ThreadId::from_u128(1),
        };
        assert_eq!(target, origin);
        assert!(matches!(
            core.update(cmd.offline()).as_slice(),
            [Effect::Action(ActionEffect::Failed(..))]
        ));
    }
}
