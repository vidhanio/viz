//! Desktop elicitation form state.

use std::collections::BTreeMap;

use viz_client::protocol::{
    FormValue, HarnessRequestId, RequestBody, RequestBodyView, RequestState, RunRequest,
};

use super::Model;

/// Maximum draft forms retained in memory.
const MAX_REQUEST_ENTRIES: usize = 128;

#[derive(Debug, Clone, Default)]
pub struct Requests {
    pub environment: String,
    pub forms: BTreeMap<HarnessRequestId, Form>,
}

impl Requests {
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

    /// Drops form drafts for `gone`, requests that left one
    /// thread's pending list.
    ///
    /// Forms of other threads stay, so switching threads never discards a
    /// half-filled question form; they are bounded by
    /// [`MAX_REQUEST_ENTRIES`].
    pub fn forget(&mut self, gone: &[HarnessRequestId]) {
        for id in gone {
            self.forms.remove(id);
        }
    }

    /// Text typed into `id`'s form that was neither submitted nor answered
    /// locally, joined in field order.
    #[must_use]
    pub fn unsent_text(&self, id: HarnessRequestId) -> Option<String> {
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
    model.core.questions().pending()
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
