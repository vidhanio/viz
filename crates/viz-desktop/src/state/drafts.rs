//! Unsent drafts as the server keeps them.
//!
//! The open draft (the selected thread's composer, or the unlaunched thread
//! being written) lives in [`super::ComposerState::draft`]; every other draft
//! waits in the environment cache. A thread's draft reuses the thread's UUID as
//! its id, so each thread has exactly one. Attachments stay on this client:
//! their bytes are local, so the synced prompt keeps only text and other
//! references.

use viz_client::{
    core::codec,
    protocol::{Draft, DraftId, DraftLaunch, DraftTarget, Placement, Prompt, PromptRef},
};

use super::{DraftData, Model, NewThread};

/// An unlaunched thread's draft waiting in the sidebar.
#[derive(Debug, Clone)]
pub struct LaunchDraft {
    pub thread: NewThread,
    pub draft: DraftData,
}

pub use viz_client::core::{DraftWrite, thread_draft};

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
    }
}

/// Folds a server draft's prompt into a local one, keeping local attachments.
fn merged(local: Option<DraftData>, prompt: &Prompt) -> DraftData {
    let mut draft = codec::decode(prompt);
    if let Some(local) = local {
        draft.retry_submission = local.retry_submission;
        draft.attachments = local.attachments;
    }
    draft
}

impl Model {
    /// Where the editor content is persisted.
    #[must_use]
    pub fn open_draft_target(&self) -> Option<(DraftId, DraftTarget)> {
        if let Some(thread) = self.selection.new_thread() {
            return Some((thread.id, DraftTarget::Launch(Box::new(launch_of(thread)))));
        }
        let thread = self.selection.selected()?;
        Some((thread_draft(thread), DraftTarget::Thread { thread }))
    }

    /// Whether `id` is the draft open in the composer.
    #[must_use]
    pub fn is_open_draft(&self, id: DraftId) -> bool {
        self.selection.new_thread().map_or_else(
            || self.selection.selected().map(thread_draft),
            |thread| Some(thread.id),
        ) == Some(id)
    }

    /// Records a draft the server saved.
    ///
    /// When the draft is open in this composer and not protected by a local
    /// write or dirty edit, updates [`super::ComposerState::draft`] in place
    /// and returns `true` so the shell syncs the editor widget.
    pub fn upsert_draft(&mut self, draft: Draft, rev: u64) -> bool {
        self.cache_mut().workspace.upsert_draft(draft.clone());
        if self.protects_draft(draft.id, rev) {
            return false;
        }
        if self.is_open_draft(draft.id) {
            if self.composer.draft_dirty {
                return false;
            }
            self.composer.draft_target = Some((draft.id, draft.target.clone()));
            let local = std::mem::take(&mut self.composer.draft);
            self.composer.draft = merged(Some(local), &draft.prompt);
            if let DraftTarget::Launch(launch) = draft.target {
                self.selection.target = crate::state::shell::ActiveTarget::Draft(Box::new(
                    new_thread_from(draft.id, *launch),
                ));
            }
            return true;
        }
        let cache = self.cache_mut();
        match draft.target {
            DraftTarget::Thread { thread } => {
                let local = cache.local.drafts.remove(&thread);
                cache
                    .local
                    .drafts
                    .insert(thread, merged(local, &draft.prompt));
            }
            DraftTarget::Launch(launch) => {
                let local = cache
                    .local
                    .launch_drafts
                    .iter()
                    .position(|waiting| waiting.thread.id == draft.id)
                    .map(|index| cache.local.launch_drafts.remove(index));
                cache.local.launch_drafts.push(LaunchDraft {
                    thread: new_thread_from(draft.id, *launch),
                    draft: merged(local.map(|waiting| waiting.draft), &draft.prompt),
                });
            }
        }
        false
    }

    /// Forgets a draft the server discarded.
    ///
    /// When the draft is open in this composer and not protected by a local
    /// write or dirty edit, clears the synced text/pills (keeping any local
    /// attachments) and returns `true` so the shell updates the editor widget.
    pub fn remove_draft(&mut self, id: DraftId, rev: u64) -> bool {
        self.cache_mut().workspace.remove_draft(id);
        if self.protects_draft(id, rev) {
            return false;
        }
        if self.is_open_draft(id) {
            if self.composer.draft_dirty {
                return false;
            }
            self.composer.draft_target = None;
            self.composer.draft.text.clear();
            self.composer.draft.pills.clear();
            return true;
        }
        let cache = self.cache_mut();
        cache
            .local
            .drafts
            .retain(|thread, _| thread_draft(*thread) != id);
        cache
            .local
            .launch_drafts
            .retain(|waiting| waiting.thread.id != id);
        false
    }

    /// Drops acknowledged draft write fences that `rev` has moved past.
    pub fn prune_draft_writes(&mut self, rev: u64) {
        self.cache_mut()
            .local
            .draft_writes
            .retain(|_, write| write.protects(rev));
    }

    fn protects_draft(&self, id: DraftId, rev: u64) -> bool {
        self.cache()
            .local
            .draft_writes
            .get(&id)
            .is_some_and(|write| write.protects(rev))
    }

    /// Replaces waiting drafts underneath newer local writes.
    pub fn set_drafts(&mut self, drafts: Vec<Draft>, rev: u64) -> bool {
        self.cache_mut().workspace.set_drafts(drafts.clone());
        let mut restored = false;
        let open = self.open_draft_target();
        let had_synced_open = self.composer.draft_target.is_some();
        let mut saw_open = false;
        if !self.composer.draft_dirty
            && let Some((id, _)) = &open
            && !self.protects_draft(*id, rev)
        {
            self.composer.draft_target = drafts
                .iter()
                .find(|draft| draft.id == *id)
                .map(|draft| (draft.id, draft.target.clone()));
        }
        let cache = self.cache_mut();
        let mut local_threads = std::mem::take(&mut cache.local.drafts);
        let mut local_launches = std::mem::take(&mut cache.local.launch_drafts);
        for draft in drafts {
            if self.protects_draft(draft.id, rev) {
                continue;
            }
            if self.is_open_draft(draft.id) {
                saw_open = true;
                if !self.composer.draft_dirty {
                    let local = std::mem::take(&mut self.composer.draft);
                    self.composer.draft = merged(Some(local), &draft.prompt);
                    if let DraftTarget::Launch(launch) = draft.target {
                        self.selection.target = crate::state::shell::ActiveTarget::Draft(Box::new(
                            new_thread_from(draft.id, *launch),
                        ));
                    }
                    restored = true;
                }
                continue;
            }
            let cache = self.cache_mut();
            match draft.target {
                DraftTarget::Thread { thread } => {
                    let local = local_threads.remove(&thread);
                    cache
                        .local
                        .drafts
                        .insert(thread, merged(local, &draft.prompt));
                }
                DraftTarget::Launch(launch) => {
                    let local = local_launches
                        .iter()
                        .position(|waiting| waiting.thread.id == draft.id)
                        .map(|index| local_launches.swap_remove(index));
                    cache.local.launch_drafts.push(LaunchDraft {
                        thread: new_thread_from(draft.id, *launch),
                        draft: merged(local.map(|waiting| waiting.draft), &draft.prompt),
                    });
                }
            }
        }
        if !saw_open
            && had_synced_open
            && !self.composer.draft_dirty
            && let Some((id, _)) = &open
            && !self.protects_draft(*id, rev)
        {
            self.composer.draft.text.clear();
            self.composer.draft.pills.clear();
            restored = true;
        }
        let cache = self.cache_mut();
        let protects = |id| {
            cache
                .local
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
        cache.local.drafts.append(&mut local_threads);
        cache.local.launch_drafts.append(&mut local_launches);
        cache
            .local
            .draft_writes
            .retain(|_, write| write.protects(rev));
        restored
    }
}

#[cfg(test)]
mod tests {
    use viz_client::{
        core::RefId,
        protocol::{Prompt, ThreadId},
    };

    use super::*;
    use crate::state::{DraftAttachment, shell::ActiveTarget};

    fn thread_draft_msg(thread: ThreadId, text: &str) -> Draft {
        Draft {
            id: thread_draft(thread),
            target: DraftTarget::Thread { thread },
            prompt: Prompt::new(text),
            updated_at: 100,
        }
    }

    #[test]
    fn live_upsert_and_remove_update_open_thread_draft() {
        let mut model = Model::new(0);
        let thread = ThreadId::from_u128(42);
        model.selection.target = ActiveTarget::Thread(thread);
        model.composer.draft.attachments.push(DraftAttachment {
            id: RefId::new(),
            name: "note.txt".into(),
            mime: "text/plain".into(),
            bytes: b"hi".to_vec().into(),
        });

        // Remote upsert updates open composer while preserving local
        // attachments.
        assert!(model.upsert_draft(thread_draft_msg(thread, "from tui"), 10));
        assert_eq!(model.composer.draft.text, "from tui");
        assert_eq!(model.composer.draft.attachments.len(), 1);
        assert!(model.composer.draft_target.is_some());

        // Local in-flight write fences remote updates until rev advances past
        // ack.
        let ticket = model.ticket();
        model.cache_mut().local.draft_writes.insert(
            thread_draft(thread),
            DraftWrite {
                ticket,
                draft: None,
                ack: Some(12),
            },
        );
        assert!(!model.upsert_draft(thread_draft_msg(thread, "stale"), 12));
        assert_eq!(model.composer.draft.text, "from tui");

        // Newer remote revision supersedes the acked local write.
        assert!(model.upsert_draft(thread_draft_msg(thread, "newer from tui"), 13));
        assert_eq!(model.composer.draft.text, "newer from tui");

        // Remote delete clears text/pills while preserving local attachments.
        assert!(model.remove_draft(thread_draft(thread), 14));
        assert_eq!(model.composer.draft.text, "");
        assert!(model.composer.draft_target.is_none());
        assert_eq!(model.composer.draft.attachments.len(), 1);
    }

    #[test]
    fn dirty_local_composer_ignores_remote_open_draft_updates() {
        let mut model = Model::new(0);
        let thread = ThreadId::from_u128(99);
        model.selection.target = ActiveTarget::Thread(thread);
        model.composer.draft_dirty = true;

        assert!(!model.upsert_draft(thread_draft_msg(thread, "remote"), 5));
        assert_eq!(model.composer.draft.text, "");
    }
}
