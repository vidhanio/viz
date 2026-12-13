//! Launch drafts in the desktop sidebar.
use super::{Model, NewThread};

/// An unlaunched thread waiting in the sidebar.
#[derive(Debug, Clone)]
pub struct WaitingLaunch {
    pub thread: NewThread,
    pub preview: String,
    pub attachments: usize,
}

impl Model {
    /// Local launches other than the open one.
    #[must_use]
    pub fn waiting_launches(&self) -> Vec<WaitingLaunch> {
        let open = self.selection.new_thread().map(|thread| thread.id);
        self.core
            .drafts()
            .launches()
            .filter(|draft| Some(draft.id) != open)
            .map(|draft| WaitingLaunch {
                thread: NewThread {
                    id: draft.id,
                    launch: draft.settings.clone(),
                },
                preview: draft.preview,
                attachments: draft.attachments,
            })
            .collect()
    }
}
