//! Local request submission and elicitation form state.

use std::collections::{BTreeMap, BTreeSet};

use viz_client::protocol::{
    FormValue, HarnessRequestId, RequestBody, RequestBodyView, RequestState, RunRequest, ThreadId,
};

use super::Model;

/// Maximum resolved request ids or draft forms retained in memory.
const MAX_REQUEST_ENTRIES: usize = 128;

#[derive(Debug, Clone, Default)]
pub struct Requests {
    pub environment: String,
    pub sending: BTreeSet<HarnessRequestId>,
    pub resolved: BTreeSet<HarnessRequestId>,
    /// Pending forms whose full body is being fetched through `request.body`.
    pub loading: BTreeSet<HarnessRequestId>,
    pub forms: BTreeMap<HarnessRequestId, Form>,
}

impl Requests {
    /// Records `id` as locally resolved while bounding [`Self::resolved`].
    pub fn mark_resolved(&mut self, id: HarnessRequestId) {
        self.forms.remove(&id);
        while self.resolved.len() >= MAX_REQUEST_ENTRIES {
            self.resolved.pop_first();
        }
        self.resolved.insert(id);
    }

    /// Returns or creates form state for `id`, evicting the oldest entry if
    /// [`Self::forms`] exceeds [`MAX_REQUEST_ENTRIES`].
    pub fn form_mut(&mut self, id: HarnessRequestId) -> &mut Form {
        if !self.forms.contains_key(&id) {
            while self.forms.len() >= MAX_REQUEST_ENTRIES {
                self.forms.pop_first();
            }
        }
        self.forms.entry(id).or_default()
    }

    /// Drops resolved ids and form drafts for `gone`, requests that left one
    /// thread's pending list.
    ///
    /// Forms of other threads stay, so switching threads never discards a
    /// half-filled question form; they are bounded by
    /// [`MAX_REQUEST_ENTRIES`].
    pub fn forget(&mut self, gone: &[HarnessRequestId]) {
        for id in gone {
            self.resolved.remove(id);
            self.loading.remove(id);
            self.forms.remove(id);
        }
    }

    /// Text typed into `id`'s form that was neither submitted nor answered
    /// locally, joined in field order.
    #[must_use]
    pub fn unsent_text(&self, id: HarnessRequestId) -> Option<String> {
        if self.sending.contains(&id) || self.resolved.contains(&id) {
            return None;
        }
        let text = self
            .forms
            .get(&id)?
            .raw_inputs
            .values()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        (!text.is_empty()).then_some(text)
    }
}

impl Model {
    /// `id`'s pending request in the open state of `thread`.
    pub fn pending_request_mut(
        &mut self,
        thread: ThreadId,
        id: HarnessRequestId,
    ) -> Option<&mut RunRequest> {
        let open = self.cache.open_thread_existing_mut(thread)?;
        let state = open.state.as_mut()?;
        state
            .requests
            .iter_mut()
            .find(|request| request.id == id && request.state == RequestState::Pending)
    }
}

/// Ids of `requests` that are pending.
pub fn pending_ids(requests: &[RunRequest]) -> impl Iterator<Item = HarnessRequestId> + '_ {
    requests
        .iter()
        .filter(|request| request.state == RequestState::Pending)
        .map(|request| request.id)
}

#[derive(Debug, Clone, Default)]
pub struct Form {
    pub step: usize,
    pub collapsed: bool,
    pub fields: BTreeMap<String, FormValue>,
    /// Unparsed raw text retained per field so stepping Back and returning
    /// preserves partial or invalid edits (such as `-` in a number field).
    pub raw_inputs: BTreeMap<String, String>,
    pub error: Option<String>,
}

pub fn pending(model: &Model) -> impl Iterator<Item = &RunRequest> {
    model
        .thread_state()
        .into_iter()
        .flat_map(|state| &state.requests)
        .filter(|request| {
            request.state == RequestState::Pending && !model.requests.resolved.contains(&request.id)
        })
}

#[must_use]
pub fn question(model: &Model) -> Option<&RunRequest> {
    pending(model).next().filter(|request| {
        matches!(
            request.body,
            RequestBodyView::Inline(RequestBody::Question { .. })
        )
    })
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{
        AttachmentCapabilities, RunId, ThreadId, ThreadState, ThreadStatus,
    };

    use super::*;
    use crate::state::shell::ActiveTarget;

    fn request(id: u128, body: RequestBodyView) -> RunRequest {
        RunRequest {
            id: HarnessRequestId::from_u128(id),
            thread: ThreadId::from_u128(1),
            run: RunId::from_u128(id),
            created_at: 0,
            body,
            state: RequestState::Pending,
        }
    }

    fn state(requests: Vec<RunRequest>) -> ThreadState {
        ThreadState {
            status: ThreadStatus::Idle,
            harness: "test".into(),
            project: None,
            worktree: None,
            cwd: "/tmp".into(),
            additional_directories: Vec::new(),
            options: Vec::new(),
            commands: Vec::new(),
            attachments: AttachmentCapabilities::default(),
            can_fork: false,
            subagents: Vec::new(),
            background: Vec::new(),
            cancellable: Vec::new(),
            live: None,
            usage: None,
            requests,
            requests_next: None,
            setup_failure: None,
            capacity: None,
        }
    }

    #[test]
    fn a_deferred_first_request_hides_the_next_question() {
        let thread = ThreadId::from_u128(1);
        let mut model = Model::new(0);
        model.selection.target = ActiveTarget::Thread(thread);
        let deferred = request(
            1,
            RequestBodyView::Deferred {
                message_preview: "large".into(),
            },
        );
        let inline = request(
            2,
            RequestBodyView::Inline(RequestBody::Question {
                message: "second".into(),
                fields: Vec::new(),
            }),
        );
        model.cache.open_thread_mut(thread).state = Some(state(vec![deferred, inline]));

        assert!(question(&model).is_none());
        assert_eq!(
            pending(&model).next().map(|request| request.id),
            Some(HarnessRequestId::from_u128(1))
        );

        model
            .cache
            .open_thread_mut(thread)
            .state
            .as_mut()
            .expect("thread state")
            .requests
            .remove(0);
        assert_eq!(
            question(&model).map(|request| request.id),
            Some(HarnessRequestId::from_u128(2))
        );
    }
}
