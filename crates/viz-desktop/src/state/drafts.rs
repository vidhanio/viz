//! Unsent drafts as the server keeps them.
//!
//! The open draft (the selected thread's composer, or the unlaunched thread
//! being written) is kept in step with the server by
//! [`viz_client::draft::DraftSync`] in the environment cache. Other drafts are
//! the workspace directory's summaries; their prompts load when they open. A
//! thread's draft reuses the thread's UUID as its id, so each thread has
//! exactly one. Local attachments stay on this client: their bytes are only
//! here, so the synced prompt keeps text, stored blobs, and other references,
//! and a draft with local attachments is parked here while another one is
//! open.

use viz_client::{
    draft::{decode, encode},
    placement::LaunchSettings,
    protocol::{BlobDigest, DraftId, DraftLaunch, DraftTarget, Prompt, PromptRef},
};

use super::{DraftData, Model, NewThread};

/// The prompt a draft syncs as: everything but local attachments. An
/// attachment already stored as a blob (a stopped prompt returned to its
/// draft) is kept.
#[must_use]
pub fn wire_prompt(draft: &DraftData) -> Prompt {
    let mut shared = DraftData {
        text: draft.text.clone(),
        pills: draft.pills.clone(),
        ..DraftData::default()
    };
    shared.pills.retain(|pill| {
        !matches!(&pill.reference.target,
            PromptRef::Attachment { id, .. } if !BlobDigest::is_valid(id))
    });
    encode(&shared)
}

/// An unlaunched thread restored from its synced launch settings.
#[must_use]
pub fn new_thread_from(id: DraftId, launch: DraftLaunch) -> NewThread {
    NewThread {
        id,
        launch: LaunchSettings::from_draft(launch),
    }
}

/// A saved prompt shown in place of `local`, keeping its local attachments.
#[must_use]
pub fn merged(local: DraftData, prompt: &Prompt) -> DraftData {
    let mut draft = decode(prompt);
    draft.retry_submission = local.retry_submission;
    draft.attachments = local.attachments;
    draft
}

/// An unlaunched thread waiting in the sidebar.
#[derive(Debug, Clone)]
pub struct WaitingLaunch {
    pub thread: NewThread,
    pub preview: String,
    pub attachments: usize,
}

impl Model {
    /// Where the editor content is persisted.
    #[must_use]
    pub fn open_draft_target(&self) -> Option<(DraftId, DraftTarget)> {
        if let Some(thread) = self.selection.new_thread() {
            return Some((
                thread.id,
                DraftTarget::Launch(Box::new(thread.launch.draft())),
            ));
        }
        let thread = self.selection.selected()?;
        Some((DraftId::for_thread(thread), DraftTarget::Thread { thread }))
    }

    /// Unlaunched threads' drafts other than the open one: those the server
    /// lists, under any unacknowledged local write.
    #[must_use]
    pub fn waiting_launches(&self) -> Vec<WaitingLaunch> {
        let cache = &self.cache;
        let open = self.selection.new_thread().map(|thread| thread.id);
        let listed = cache
            .workspace
            .draft_summaries()
            .filter(|summary| cache.local.sync.local_draft(summary.id).is_none())
            .map(|summary| (summary.id, &summary.target, summary.preview.clone()));
        let local = cache
            .local
            .sync
            .local_drafts()
            .map(|draft| (draft.id, &draft.target, draft.prompt.preview()));
        listed
            .chain(local)
            .filter(|(id, ..)| Some(*id) != open)
            .filter_map(|(id, target, preview)| match target {
                DraftTarget::Launch(launch) => Some(WaitingLaunch {
                    thread: new_thread_from(id, (**launch).clone()),
                    preview,
                    attachments: cache
                        .local
                        .drafts
                        .get(&id)
                        .map_or(0, |parked| parked.attachments.len()),
                }),
                DraftTarget::Thread { .. } => None,
            })
            .collect()
    }
}
