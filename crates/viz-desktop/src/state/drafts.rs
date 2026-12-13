//! Launch drafts in the desktop sidebar.
use viz_client::{
    placement::LaunchSettings,
    protocol::{DraftId, DraftLaunch},
};

use super::{Model, NewThread};

/// An unlaunched thread restored from its synced launch settings.
#[must_use]
pub fn new_thread_from(id: DraftId, launch: DraftLaunch) -> NewThread {
    NewThread {
        id,
        launch: LaunchSettings::from_draft(launch),
    }
}

/// An unlaunched thread waiting in the sidebar.
#[derive(Debug, Clone)]
pub struct WaitingLaunch {
    pub thread: NewThread,
    pub preview: String,
    pub attachments: usize,
}

impl Model {
    /// Unlaunched threads' drafts other than the open one: those the server
    /// lists, under any unacknowledged local write.
    #[must_use]
    pub fn waiting_launches(&self) -> Vec<WaitingLaunch> {
        let open = self.selection.new_thread().map(|thread| thread.id);
        self.core
            .drafts()
            .launches(self.core.workspace())
            .filter(|draft| Some(draft.id) != open)
            .map(|draft| WaitingLaunch {
                thread: new_thread_from(draft.id, draft.settings.clone()),
                preview: draft.preview,
                attachments: draft.attachments,
            })
            .collect()
    }
}
