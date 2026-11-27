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

/// Latest local intent and its server snapshot fence.
#[derive(Debug, Clone)]
pub struct DraftWrite {
    pub ticket: super::Ticket,
    pub draft: Option<Draft>,
    pub ack: Option<u64>,
}

impl DraftWrite {
    pub fn protects(&self, rev: u64) -> bool {
        self.ack.is_none_or(|ack| rev <= ack)
    }
}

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
        draft.retry_submission = local.retry_submission;
        draft.attachments = local.attachments;
        draft.attachment_statuses = local.attachment_statuses;
    }
    draft
}

impl Model {
    /// Where the editor content is persisted.
    #[must_use]
    pub fn open_draft_target(&self) -> Option<(DraftId, DraftTarget)> {
        if let Some(thread) = &self.selection.new_thread {
            return Some((thread.id, DraftTarget::Launch(Box::new(launch_of(thread)))));
        }
        let thread = self.selection.selected?;
        Some((thread_draft(thread), DraftTarget::Thread { thread }))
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
    pub fn upsert_draft(&mut self, draft: Draft, rev: u64) {
        if self.protects_draft(draft.id, rev) || self.is_open_draft(draft.id) {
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
    pub fn remove_draft(&mut self, id: DraftId, rev: u64) {
        if self.protects_draft(id, rev) || self.is_open_draft(id) {
            return;
        }
        let cache = self.cache_mut();
        cache.drafts.retain(|thread, _| thread_draft(*thread) != id);
        cache
            .launch_drafts
            .retain(|waiting| waiting.thread.id != id);
    }

    fn protects_draft(&self, id: DraftId, rev: u64) -> bool {
        self.cache()
            .draft_writes
            .get(&id)
            .is_some_and(|write| write.protects(rev))
    }

    /// Replaces waiting drafts underneath newer local writes.
    pub fn set_drafts(&mut self, drafts: Vec<Draft>, rev: u64) -> bool {
        let mut restored = false;
        let open = self.open_draft_target();
        if !self.composer.draft_dirty
            && self.composer.editing_queued.is_none()
            && let Some((id, _)) = &open
            && !self.protects_draft(*id, rev)
        {
            self.composer.draft_target = drafts
                .iter()
                .find(|draft| draft.id == *id)
                .map(|draft| (draft.id, draft.target.clone()));
        }
        let cache = self.cache_mut();
        let mut local_threads = std::mem::take(&mut cache.drafts);
        let mut local_launches = std::mem::take(&mut cache.launch_drafts);
        for draft in drafts {
            if self.protects_draft(draft.id, rev) {
                continue;
            }
            if self.is_open_draft(draft.id) {
                if self.composer.draft.is_empty()
                    && !self.composer.draft_dirty
                    && self.composer.editing_queued.is_none()
                {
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
        let cache = self.cache_mut();
        let protects = |id| {
            cache
                .draft_writes
                .get(&id)
                .is_some_and(|write| write.protects(rev))
        };
        local_threads.retain(|thread, draft| {
            protects(thread_draft(*thread))
                || !draft.attachments.is_empty()
                || draft.retry_submission.is_some()
        });
        local_launches.retain(|draft| {
            protects(draft.thread.id)
                || !draft.draft.attachments.is_empty()
                || draft.draft.retry_submission.is_some()
        });
        cache.drafts.append(&mut local_threads);
        cache.launch_drafts.append(&mut local_launches);
        cache.draft_writes.retain(|_, write| write.protects(rev));
        restored
    }
}
