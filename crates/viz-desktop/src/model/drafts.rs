//! Unsent drafts as the server keeps them.
//!
//! The open draft (the selected thread's composer, or the unlaunched thread
//! being written) lives in [`super::ComposerState::draft`]; every other draft
//! waits in the environment cache. A thread's draft reuses the thread's UUID as
//! its id, so each thread has exactly one. Attachments stay on this client:
//! their bytes are local, so the synced prompt keeps only text and other
//! references.

use viz_client::protocol::{
    Draft, DraftId, DraftLaunch, DraftTarget, Placement, Prompt, PromptRef, ThreadId,
};

use super::{DraftData, Model, NewThread};
use crate::composer::codec;

/// An unlaunched thread's draft waiting in the sidebar.
#[derive(Debug, Clone)]
pub struct LaunchDraft {
    pub thread: NewThread,
    pub draft: DraftData,
}

/// What the server holds for the open draft, compared after each update to
/// decide whether to save or discard it.
pub type Synced = Option<(DraftId, DraftTarget, Prompt)>;

/// The id of `thread`'s composer draft.
#[must_use]
pub const fn thread_draft(thread: ThreadId) -> DraftId {
    DraftId::from_uuid(thread.as_uuid())
}

/// The prompt a draft syncs as: everything but local attachments.
#[must_use]
pub fn wire_prompt(draft: &DraftData) -> Prompt {
    let mut shared = DraftData {
        text: draft.text.clone(),
        pills: draft.pills.clone(),
        ..DraftData::default()
    };
    shared
        .pills
        .retain(|pill| !matches!(pill.reference.target, PromptRef::Attachment { .. }));
    codec::encode(&shared)
}

/// Whether a synced prompt carries anything worth keeping.
#[must_use]
pub fn is_blank(prompt: &Prompt) -> bool {
    prompt.text.trim().is_empty() && prompt.refs.is_empty()
}

/// The launch settings an unlaunched thread syncs with.
#[must_use]
pub fn launch_of(thread: &NewThread) -> DraftLaunch {
    DraftLaunch {
        placement: Placement {
            project: thread.project.clone(),
            worktree: thread.worktree.clone(),
            harness: thread.harness.clone(),
            ..Placement::default()
        },
        remote_base: thread.remote_base,
        access: thread.access.clone(),
        options: thread.options.clone(),
    }
}

/// An unlaunched thread restored from its synced launch settings.
#[must_use]
pub fn new_thread_from(id: DraftId, launch: DraftLaunch) -> NewThread {
    NewThread {
        id,
        project: launch.placement.project,
        worktree: launch.placement.worktree,
        remote_base: launch.remote_base,
        harness: launch.placement.harness,
        options: launch.options,
        access: launch.access,
        sending: false,
        loading_choices: false,
    }
}

/// Folds a server draft's prompt into a local one, keeping local attachments.
fn merged(local: Option<DraftData>, prompt: &Prompt) -> DraftData {
    let mut draft = codec::decode(prompt);
    if let Some(local) = local {
        draft.attachments = local.attachments;
        draft.attachment_statuses = local.attachment_statuses;
    }
    draft
}

impl Model {
    /// The open draft as the server would hold it, if any is open.
    #[must_use]
    pub fn open_draft(&self) -> Option<(DraftId, DraftTarget, Prompt)> {
        let prompt = wire_prompt(&self.composer.draft);
        if let Some(thread) = &self.selection.new_thread {
            return Some((
                thread.id,
                DraftTarget::Launch(Box::new(launch_of(thread))),
                prompt,
            ));
        }
        let thread = self.selection.selected?;
        Some((thread_draft(thread), DraftTarget::Thread { thread }, prompt))
    }

    /// Whether `id` is the draft open in the composer.
    #[must_use]
    pub fn is_open_draft(&self, id: DraftId) -> bool {
        self.selection.new_thread.as_ref().map_or_else(
            || self.selection.selected.map(thread_draft),
            |thread| Some(thread.id),
        ) == Some(id)
    }

    /// Records a draft the server saved, unless it is open here: the composer
    /// is the newer copy.
    pub fn upsert_draft(&mut self, draft: Draft) {
        if self.is_open_draft(draft.id) {
            return;
        }
        let cache = self.cache_mut();
        match draft.target {
            DraftTarget::Thread { thread } => {
                let local = cache.drafts.remove(&thread);
                cache.drafts.insert(thread, merged(local, &draft.prompt));
            }
            DraftTarget::Launch(launch) => {
                let local = cache
                    .launch_drafts
                    .iter()
                    .position(|waiting| waiting.thread.id == draft.id)
                    .map(|index| cache.launch_drafts.remove(index));
                cache.launch_drafts.push(LaunchDraft {
                    thread: new_thread_from(draft.id, *launch),
                    draft: merged(local.map(|waiting| waiting.draft), &draft.prompt),
                });
            }
        }
    }

    /// Forgets a draft the server discarded, unless it is open here.
    pub fn remove_draft(&mut self, id: DraftId) {
        if self.is_open_draft(id) {
            return;
        }
        let cache = self.cache_mut();
        cache.drafts.retain(|thread, _| thread_draft(*thread) != id);
        cache
            .launch_drafts
            .retain(|waiting| waiting.thread.id != id);
    }

    /// Replaces every waiting draft with the server's list.
    pub fn set_drafts(&mut self, drafts: Vec<Draft>) -> bool {
        let mut restored = false;
        let open = self.open_draft();
        self.composer.synced = open.and_then(|(id, ..)| {
            drafts
                .iter()
                .find(|draft| draft.id == id)
                .map(|draft| (draft.id, draft.target.clone(), draft.prompt.clone()))
        });
        let cache = self.cache_mut();
        let mut local_threads = std::mem::take(&mut cache.drafts);
        let mut local_launches = std::mem::take(&mut cache.launch_drafts);
        for draft in drafts {
            if self.is_open_draft(draft.id) {
                if self.composer.draft.is_empty() {
                    self.composer.draft = codec::decode(&draft.prompt);
                    if let DraftTarget::Launch(launch) = draft.target {
                        self.selection.new_thread = Some(new_thread_from(draft.id, *launch));
                    }
                    restored = true;
                }
                continue;
            }
            let cache = self.cache_mut();
            match draft.target {
                DraftTarget::Thread { thread } => {
                    let local = local_threads.remove(&thread);
                    cache.drafts.insert(thread, merged(local, &draft.prompt));
                }
                DraftTarget::Launch(launch) => {
                    let local = local_launches
                        .iter()
                        .position(|waiting| waiting.thread.id == draft.id)
                        .map(|index| local_launches.swap_remove(index));
                    cache.launch_drafts.push(LaunchDraft {
                        thread: new_thread_from(draft.id, *launch),
                        draft: merged(local.map(|waiting| waiting.draft), &draft.prompt),
                    });
                }
            }
        }
        restored
    }
}
