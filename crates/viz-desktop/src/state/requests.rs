//! Local request submission and elicitation form state.

use std::collections::{BTreeMap, BTreeSet};

use viz_client::protocol::{FormValue, HarnessRequestId, RequestBody, RequestState, RunRequest};

use super::Model;

/// Maximum resolved request ids or draft forms retained in memory.
const MAX_REQUEST_ENTRIES: usize = 128;

#[derive(Debug, Clone, Default)]
pub struct Requests {
    pub environment: String,
    pub sending: BTreeSet<HarnessRequestId>,
    pub resolved: BTreeSet<HarnessRequestId>,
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
    /// Pruning used to keep only the requests of whichever thread's state
    /// arrived last, so opening thread B discarded the half-filled question
    /// form of thread A; returning to A showed it blank. Forms of other
    /// threads now stay, bounded by [`MAX_REQUEST_ENTRIES`].
    pub fn forget(&mut self, gone: &[HarnessRequestId]) {
        for id in gone {
            self.resolved.remove(id);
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
    pending(model).find(|request| matches!(request.body, RequestBody::Question { .. }))
}
