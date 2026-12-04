//! The editor's text kept as a server draft — for both open threads and
//! not-yet-launched threads — so it survives switching threads, quitting, and
//! live-syncs between desktop and TUI.
//!
//! A thread draft loads into an empty editor on its first snapshot; a
//! pre-launch draft loads for the active project when starting a new thread.
//! Both save shortly after typing stops, on submit, on leave, and before
//! quitting, and mirror remote server updates live when no local edit is
//! pending. Slash commands are never saved as drafts.

use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use viz_client::{
    core::{DraftWrite, Ticket, codec, thread_draft},
    protocol::{
        DeleteDraft, Draft, DraftId, DraftLaunch, DraftTarget, Placement, Prompt, SaveDraft,
        ThreadId,
    },
};

use super::{App, Effect, Job};

/// Quiet time after the last edit before saving.
const SAVE_DELAY: Duration = Duration::from_millis(350);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftSlot {
    Thread(ThreadId),
    Launch(DraftId),
}

impl DraftSlot {
    const fn id(self) -> DraftId {
        match self {
            Self::Thread(thread) => thread_draft(thread),
            Self::Launch(id) => id,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct DraftSync {
    /// Which server draft the editor currently mirrors.
    slot: Option<DraftSlot>,
    /// Most recent accepted or attempted prompt for the slot.
    synced: Prompt,
    /// Values supplied by the remote launch draft. Local picker and CLI
    /// choices take precedence when a new remote revision arrives.
    pub(super) inherited: DraftLaunch,
    /// The last write of `synced` failed, so the server may not have it.
    failed: bool,
    /// When to save the editor's text.
    due: Option<Instant>,
    /// Revision fences for local saves/deletes so our own echoes and stale
    /// broadcasts never clobber newer local edits.
    writes: HashMap<DraftId, DraftWrite>,
    tickets: Ticket,
}

impl DraftSync {
    const fn next_ticket(&mut self) -> Ticket {
        self.tickets.next()
    }

    fn reset_slot(&mut self) {
        self.slot = None;
        self.synced = Prompt::default();
        self.inherited = DraftLaunch::default();
        self.failed = false;
        self.due = None;
    }

    fn protects(&self, id: DraftId, rev: u64) -> bool {
        self.writes
            .get(&id)
            .is_some_and(|write| write.protects(rev))
    }
}

impl App {
    /// When the editor's text should be saved, if it changed.
    pub const fn draft_due(&self) -> Option<Instant> {
        self.draft.due
    }

    /// Schedules a save when the editor's text differs from the server's.
    pub fn track_draft(&mut self) {
        if self.draft.slot.is_none() && self.thread.is_none() {
            self.draft.slot = Some(DraftSlot::Launch(DraftId::new()));
        }
        if self.draft.slot.is_some()
            && (self.draft.failed || self.draft_prompt() != self.draft.synced)
        {
            self.draft.due = Some(Instant::now() + SAVE_DELAY);
        } else {
            self.draft.due = None;
        }
    }

    /// Saves the editor's text now if it differs from the server's.
    pub fn flush_draft(&mut self) {
        if let Some(job) = self.draft_job() {
            self.effects.push(Effect::Job(job));
        }
    }

    /// Deletes any saved pre-launch draft once the new thread has launched.
    pub(super) fn clear_launch_draft(&mut self) {
        if let Some(DraftSlot::Launch(id)) = self.draft.slot.take() {
            if !self.draft.synced.text.trim().is_empty() {
                let job = self.record_draft_write(id, None);
                self.effects.push(Effect::Job(job));
            }
            self.draft.reset_slot();
        }
    }

    /// The request that brings the server's draft up to date, if any.
    pub fn draft_job(&mut self) -> Option<Job> {
        self.draft.due = None;
        let slot = self.draft.slot?;
        let prompt = self.draft_prompt();
        if prompt == self.draft.synced && !self.draft.failed {
            return None;
        }
        let (id, target) = match slot {
            DraftSlot::Thread(thread) => (thread_draft(thread), DraftTarget::Thread { thread }),
            DraftSlot::Launch(id) => (
                id,
                DraftTarget::Launch(Box::new(DraftLaunch {
                    placement: Placement {
                        project: self.settings.project.clone(),
                        worktree: self.settings.worktree.clone(),
                        harness: self.settings.harness.clone(),
                        model: self.settings.model.clone(),
                        thinking: self.settings.thinking.clone(),
                    },
                    remote_base: self.draft.inherited.remote_base,
                    options: self.settings.options.clone(),
                })),
            ),
        };
        let draft = (!prompt.text.trim().is_empty()).then(|| Draft {
            id,
            target,
            prompt: prompt.clone(),
            updated_at: now_ms(),
        });
        let job = self.record_draft_write(id, draft);
        self.draft.synced = prompt;
        self.draft.failed = false;
        Some(job)
    }

    /// Records the server revision that acknowledged our draft write.
    pub(super) fn on_draft_synced(&mut self, draft: DraftId, ticket: Ticket, rev: u64) {
        if let Some(write) = self.draft.writes.get_mut(&draft) {
            write.acknowledge(ticket, rev);
        }
    }

    /// Replays unacknowledged editor changes once a new connection is ready.
    pub(crate) fn retry_draft_writes(&mut self) {
        self.draft.writes.retain(|_, write| write.ack.is_none());
        self.effects.extend(
            self.draft
                .writes
                .iter()
                .map(|(&id, write)| Effect::Job(write_job(id, write))),
        );
    }

    /// Releases the write fence after a failed draft save/delete and flashes
    /// the error.
    pub(super) fn on_draft_failed(
        &mut self,
        draft: DraftId,
        ticket: Ticket,
        action: &'static str,
        error: &str,
    ) {
        if self
            .draft
            .writes
            .get(&draft)
            .is_some_and(|write| write.ticket == ticket)
        {
            self.draft.writes.remove(&draft);
            // Keep the editor's text dirty so the next edit, leave, or quit
            // writes it again.
            if self.draft.slot.map(DraftSlot::id) == Some(draft) {
                self.draft.failed = true;
            }
            self.on_failed(action, error);
        }
    }

    /// Drops acknowledged write fences that `rev` has moved past.
    pub(super) fn prune_draft_writes(&mut self, rev: u64) {
        self.draft.writes.retain(|_, write| write.protects(rev));
    }

    /// Saves the current draft and empties the editor for the next thread.
    pub(super) fn leave_draft(&mut self) {
        let had_draft = self.draft.slot.is_some();
        self.flush_draft();
        self.draft.reset_slot();
        if had_draft {
            self.editor.set_text("");
            self.attachments.clear();
            self.completion = None;
        }
    }

    /// Takes up `thread`'s server draft on its first snapshot; an editor
    /// already holding text keeps it, and saves it over the server's.
    pub(super) fn load_draft(&mut self, thread: ThreadId) {
        if self.draft.slot == Some(DraftSlot::Thread(thread)) {
            return;
        }
        let saved = self
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.draft(thread_draft(thread)))
            .map(|draft| codec::decode(&draft.prompt))
            .unwrap_or_default();
        self.draft.slot = Some(DraftSlot::Thread(thread));
        self.draft.synced = codec::encode(&saved);
        self.draft.due = None;
        if self.editor.is_empty() {
            self.set_editor_draft(saved);
        } else {
            self.track_draft();
        }
    }

    /// Takes up the latest pre-launch server draft for the active project, if
    /// one exists, or arms a fresh launch draft slot.
    pub(super) fn load_launch_draft(&mut self) {
        if self.thread.is_some() || matches!(self.draft.slot, Some(DraftSlot::Launch(_))) {
            return;
        }
        let project = self.settings.project.as_deref();
        let existing = self.workspace.as_ref().and_then(|workspace| {
            workspace
                .drafts()
                .filter(|draft| match &draft.target {
                    DraftTarget::Launch(launch) => launch.placement.project.as_deref() == project,
                    DraftTarget::Thread { .. } => false,
                })
                .max_by_key(|draft| draft.updated_at)
        });
        let launch = existing.and_then(|draft| match &draft.target {
            DraftTarget::Launch(launch) => Some((**launch).clone()),
            DraftTarget::Thread { .. } => None,
        });
        let (id, saved) = existing.map_or_else(
            || (DraftId::new(), codec::DraftData::default()),
            |draft| (draft.id, codec::decode(&draft.prompt)),
        );
        if let Some(launch) = launch {
            self.adopt_launch(launch);
        }
        self.draft.slot = Some(DraftSlot::Launch(id));
        self.draft.synced = codec::encode(&saved);
        self.draft.due = None;
        if self.editor.is_empty() && !saved.is_empty() {
            self.set_editor_draft(saved);
        } else if !self.editor.is_empty() {
            self.track_draft();
        }
    }

    /// Reconciles the open editor with a full workspace snapshot (initial
    /// connect or reconnect).
    pub(super) fn sync_draft_from_snapshot(&mut self, rev: u64) {
        if let Some(thread) = self.thread {
            let id = thread_draft(thread);
            if self.draft.slot != Some(DraftSlot::Thread(thread)) {
                self.load_draft(thread);
            } else if let Some(draft) = self
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.draft(id))
                .cloned()
            {
                self.on_remote_draft_upsert(&draft, rev);
            } else if !self.draft.synced.text.is_empty() {
                self.on_remote_draft_removed(id, rev);
            }
        } else if !matches!(self.draft.slot, Some(DraftSlot::Launch(_))) {
            self.load_launch_draft();
        } else if let Some(DraftSlot::Launch(id)) = self.draft.slot {
            if let Some(draft) = self
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.draft(id))
                .cloned()
            {
                self.on_remote_draft_upsert(&draft, rev);
            } else if !self.draft.synced.text.is_empty() {
                self.on_remote_draft_removed(id, rev);
            }
        }
        self.prune_draft_writes(rev);
    }

    /// Mirrors a server `DraftUpsert` into the open editor when it targets the
    /// active thread/launch slot and no local edit is pending.
    pub(super) fn on_remote_draft_upsert(&mut self, draft: &Draft, rev: u64) {
        if self.is_slash_command() {
            return;
        }
        let matched = match (self.thread, self.draft.slot, &draft.target) {
            (Some(thread), Some(DraftSlot::Thread(slot_thread)), _) if slot_thread == thread => {
                draft.id == thread_draft(thread)
            }
            (Some(thread), None, _) if draft.id == thread_draft(thread) => {
                self.draft.slot = Some(DraftSlot::Thread(thread));
                true
            }
            (None, Some(DraftSlot::Launch(id)), _) if draft.id == id => true,
            (None, _, DraftTarget::Launch(launch))
                if self.editor.is_empty()
                    && self
                        .draft
                        .slot
                        .is_none_or(|slot| !self.has_local_pending(slot.id(), rev))
                    && launch.placement.project.as_deref() == self.settings.project.as_deref() =>
            {
                self.draft.slot = Some(DraftSlot::Launch(draft.id));
                true
            }
            _ => false,
        };
        if !matched || self.has_local_pending(draft.id, rev) {
            return;
        }
        if let DraftTarget::Launch(launch) = &draft.target {
            self.adopt_launch((**launch).clone());
        }
        let incoming = codec::decode(&draft.prompt);
        let prompt = codec::encode(&incoming);
        if self.draft.synced != prompt {
            self.draft.synced = prompt;
            self.set_editor_draft(incoming);
        }
    }

    /// Shows a saved draft in the editor with the mentions that keep its
    /// references.
    fn set_editor_draft(&mut self, draft: codec::DraftData) {
        self.editor.set_draft(draft);
        self.completion = None;
    }

    /// Takes a pre-launch draft's launch target for fields the user has not
    /// set, so a draft started elsewhere launches where it was meant to and
    /// is saved back unchanged. Explicit settings (command-line flags, or a
    /// choice made here) win.
    fn adopt_launch(&mut self, launch: DraftLaunch) {
        let settings = &mut self.settings;
        let inherited = &mut self.draft.inherited;
        let placement = launch.placement;
        let prior = &mut inherited.placement;
        inherit(&mut settings.harness, &mut prior.harness, placement.harness);
        inherit(&mut settings.model, &mut prior.model, placement.model);
        inherit(
            &mut settings.thinking,
            &mut prior.thinking,
            placement.thinking,
        );
        inherit(
            &mut settings.worktree,
            &mut prior.worktree,
            placement.worktree,
        );
        inherited.remote_base =
            launch.remote_base && settings.worktree == inherited.placement.worktree;
        for (id, old) in std::mem::take(&mut inherited.options) {
            if settings.options.get(&id) == Some(&old) {
                settings.options.remove(&id);
            }
        }
        for (id, value) in launch.options {
            if let std::collections::btree_map::Entry::Vacant(slot) =
                settings.options.entry(id.clone())
            {
                slot.insert(value.clone());
                inherited.options.insert(id, value);
            }
        }
    }

    /// Clears the open editor when another client discards or submits the
    /// active draft and no local edit is pending.
    pub(super) fn on_remote_draft_removed(&mut self, id: DraftId, rev: u64) {
        if self.is_slash_command() {
            return;
        }
        if self.draft.slot.map(DraftSlot::id) != Some(id) || self.has_local_pending(id, rev) {
            return;
        }
        self.draft.synced = Prompt::default();
        if !self.editor.is_empty() {
            self.editor.set_text("");
            self.completion = None;
        }
    }

    fn record_draft_write(&mut self, id: DraftId, draft: Option<Draft>) -> Job {
        let write = DraftWrite::pending(self.draft.next_ticket(), draft);
        let job = write_job(id, &write);
        self.draft.writes.insert(id, write);
        job
    }

    fn has_local_pending(&self, id: DraftId, rev: u64) -> bool {
        self.draft.failed
            || self.draft.due.is_some()
            || self.draft_prompt() != self.draft.synced
            || self.draft.protects(id, rev)
    }

    fn is_slash_command(&self) -> bool {
        self.editor.text().trim_start().starts_with('/')
    }

    fn draft_prompt(&self) -> Prompt {
        if self.is_slash_command() {
            Prompt::default()
        } else {
            codec::encode(&self.editor.draft())
        }
    }
}

fn inherit<T: Clone + PartialEq>(value: &mut Option<T>, previous: &mut Option<T>, next: Option<T>) {
    if value.is_none() || value == previous {
        value.clone_from(&next);
        *previous = next;
    } else {
        *previous = None;
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn write_job(id: DraftId, write: &DraftWrite) -> Job {
    write.draft.as_ref().map_or_else(
        || Job::DeleteDraft {
            ticket: write.ticket,
            delete: DeleteDraft { draft: id },
        },
        |draft| Job::SaveDraft {
            ticket: write.ticket,
            save: Box::new(SaveDraft {
                draft: draft.clone(),
            }),
        },
    )
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{PromptRef, WorkspaceChange, WorkspaceSnapshot};

    use super::*;
    use crate::app::{Context, Settings};

    fn app_with_draft(thread: ThreadId, text: &str) -> App {
        let mut app = App::new(
            Context {
                same_host: true,
                hostname: "box".into(),
                environment: "test".into(),
                cwd: "/tmp".into(),
            },
            Settings::default(),
        );
        app.workspace = Some(viz_client::workspace::WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                projects: Vec::new(),
                threads: Vec::new(),
                delegated: Vec::new(),
                drafts: vec![Draft {
                    id: thread_draft(thread),
                    target: DraftTarget::Thread { thread },
                    prompt: Prompt::new(text),
                    updated_at: 0,
                }],
            },
        ));
        app.thread = Some(thread);
        app.take_effects();
        app
    }

    #[test]
    fn loads_saves_and_clears_the_thread_draft() {
        let thread = ThreadId::from_u128(7);
        let mut app = app_with_draft(thread, "half a thought");
        app.load_draft(thread);
        assert_eq!(app.editor.text(), "half a thought");
        assert!(app.draft_job().is_none(), "an unchanged draft is not saved");

        app.editor.insert(" more");
        app.track_draft();
        assert!(app.draft_due().is_some());
        let Some(Job::SaveDraft { save, .. }) = app.draft_job() else {
            panic!("expected a save");
        };
        assert_eq!(save.draft.prompt.text, "half a thought more");
        assert!(app.draft_due().is_none());

        app.editor.set_text("/diff");
        assert!(
            matches!(app.draft_job(), Some(Job::DeleteDraft { .. })),
            "a slash command is not a draft"
        );
    }

    #[test]
    fn loads_saves_and_clears_pre_launch_draft() {
        let mut app = App::new(
            Context {
                same_host: true,
                hostname: "box".into(),
                environment: "test".into(),
                cwd: "/tmp".into(),
            },
            Settings {
                project: Some("/tmp/repo".into()),
                ..Settings::default()
            },
        );
        let id = DraftId::new();
        app.workspace = Some(viz_client::workspace::WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                projects: Vec::new(),
                threads: Vec::new(),
                delegated: Vec::new(),
                drafts: vec![Draft {
                    id,
                    target: DraftTarget::Launch(Box::new(DraftLaunch {
                        placement: Placement {
                            project: Some("/tmp/repo".into()),
                            worktree: None,
                            harness: None,
                            model: None,
                            thinking: None,
                        },
                        remote_base: false,
                        options: std::collections::BTreeMap::new(),
                    })),
                    prompt: Prompt::new("before launch"),
                    updated_at: 100,
                }],
            },
        ));
        app.take_effects();
        app.load_launch_draft();
        assert_eq!(app.editor.text(), "before launch");

        app.editor.insert("!");
        app.track_draft();
        let Some(Job::SaveDraft { save, .. }) = app.draft_job() else {
            panic!("expected launch draft save");
        };
        assert_eq!(save.draft.id, id);
        assert!(matches!(save.draft.target, DraftTarget::Launch(_)));

        app.clear_launch_draft();
        assert!(matches!(
            app.take_effects().as_slice(),
            [Effect::Job(Job::DeleteDraft {
                delete: DeleteDraft { draft },
                ..
            })] if *draft == id
        ));
    }

    #[test]
    fn editing_a_desktop_launch_draft_keeps_its_references_and_target() {
        let mut app = App::new(
            Context {
                same_host: true,
                hostname: "box".into(),
                environment: "test".into(),
                cwd: "/tmp".into(),
            },
            Settings {
                project: Some("/tmp/repo".into()),
                model: Some("cli-model".into()),
                ..Settings::default()
            },
        );
        let mut prompt = Prompt::new(String::new());
        let file = prompt.reference(
            "@main.rs",
            PromptRef::File {
                path: "main.rs".into(),
                directory: false,
            },
        );
        let skill = prompt.reference(
            "$review",
            PromptRef::Skill {
                name: "review".into(),
            },
        );
        prompt.text = format!("check {file} with {skill}");
        let placement = Placement {
            project: Some("/tmp/repo".into()),
            worktree: None,
            harness: Some("codex".into()),
            model: Some("desktop-model".into()),
            thinking: Some("high".into()),
        };
        app.workspace = Some(viz_client::workspace::WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                projects: Vec::new(),
                threads: Vec::new(),
                delegated: Vec::new(),
                drafts: vec![Draft {
                    id: DraftId::new(),
                    target: DraftTarget::Launch(Box::new(DraftLaunch {
                        placement,
                        remote_base: false,
                        options: std::collections::BTreeMap::new(),
                    })),
                    prompt: prompt.clone(),
                    updated_at: 100,
                }],
            },
        ));
        app.take_effects();
        app.load_launch_draft();
        assert_eq!(app.editor.text(), "check @main.rs with $review");

        app.editor.insert(" please");
        app.track_draft();
        let Some(Job::SaveDraft { save, .. }) = app.draft_job() else {
            panic!("expected launch draft save");
        };
        assert_eq!(save.draft.prompt.refs, prompt.refs);
        let DraftTarget::Launch(launch) = &save.draft.target else {
            panic!("expected a launch draft");
        };
        assert_eq!(launch.placement.harness.as_deref(), Some("codex"));
        assert_eq!(launch.placement.thinking.as_deref(), Some("high"));
        assert_eq!(
            launch.placement.model.as_deref(),
            Some("cli-model"),
            "an explicit setting wins over the draft's"
        );
    }

    #[test]
    fn leaving_saves_and_empties_the_editor() {
        let thread = ThreadId::from_u128(7);
        let mut app = app_with_draft(thread, "");
        app.load_draft(thread);
        app.editor.insert("for later");
        app.leave_draft();
        assert!(app.editor.is_empty());
        assert!(matches!(
            app.take_effects().as_slice(),
            [Effect::Job(Job::SaveDraft { .. })]
        ));
    }

    #[test]
    fn failed_save_keeps_local_edits_when_a_snapshot_arrives() {
        let thread = ThreadId::from_u128(8);
        let mut app = app_with_draft(thread, "server");
        app.load_draft(thread);
        app.editor.insert(" + local");
        let Some(Job::SaveDraft { ticket, .. }) = app.draft_job() else {
            panic!("expected a save");
        };
        app.on_draft_failed(thread_draft(thread), ticket, "save draft", "failed");
        app.sync_draft_from_snapshot(2);
        assert_eq!(app.editor.text(), "server + local");
        let Some(Job::SaveDraft { save, .. }) = app.draft_job() else {
            panic!("expected to retry the save");
        };
        assert_eq!(save.draft.prompt.text, "server + local");
    }

    #[test]
    fn live_launch_draft_refreshes_targets_without_rebinding_literal_mentions() {
        let mut app = crate::app::tests::app();
        app.settings.model = Some("explicit-model".into());
        app.load_launch_draft();
        let id = DraftId::new();
        let first = PromptRef::Thread {
            thread: ThreadId::from_u128(21),
        };
        let second = PromptRef::Thread {
            thread: ThreadId::from_u128(22),
        };
        let retargeted = PromptRef::Thread {
            thread: ThreadId::from_u128(23),
        };
        let draft = |left, harness: &str| {
            let mut prompt = Prompt::default();
            let a = prompt.reference("&Fix export", left);
            let b = prompt.reference("&Fix export", second.clone());
            prompt.text = format!("{a}, {b}; literal &Fix export");
            Draft {
                id,
                target: DraftTarget::Launch(Box::new(DraftLaunch {
                    placement: Placement {
                        harness: Some(harness.into()),
                        model: Some("remote-model".into()),
                        ..Placement::default()
                    },
                    ..DraftLaunch::default()
                })),
                prompt,
                updated_at: 1,
            }
        };
        app.on_remote_draft_upsert(&draft(first, "claude"), 2);
        app.on_remote_draft_upsert(&draft(retargeted.clone(), "codex"), 3);
        app.edited(format!("📝 {}.", app.editor.text()));
        let Some(Job::SaveDraft { save, .. }) = app.draft_job() else {
            panic!("expected a save");
        };
        assert_eq!(save.draft.prompt.refs, [retargeted, second]);
        assert!(save.draft.prompt.text.ends_with("; literal &Fix export."));
        let DraftTarget::Launch(launch) = &save.draft.target else {
            panic!("expected a launch draft");
        };
        assert_eq!(launch.placement.harness.as_deref(), Some("codex"));
        assert_eq!(launch.placement.model.as_deref(), Some("explicit-model"));
    }

    #[test]
    fn live_syncs_remote_draft_updates_and_deletes_without_clobbering_local_edits() {
        let thread = ThreadId::from_u128(11);
        let mut app = app_with_draft(thread, "");
        app.load_draft(thread);

        // Remote client saves draft text while thread is open in TUI.
        app.on_change(viz_client::core::Change::Workspace {
            seq: 2,
            changes: vec![WorkspaceChange::DraftUpsert {
                draft: Box::new(Draft {
                    id: thread_draft(thread),
                    target: DraftTarget::Thread { thread },
                    prompt: Prompt::new("from desktop"),
                    updated_at: 10,
                }),
            }],
        });
        assert_eq!(app.editor.text(), "from desktop");
        assert!(
            app.draft_job().is_none(),
            "remote sync must not echo back a save"
        );

        // Local edit is fenced while unflushed and until rev moves past ack.
        app.editor.insert(" + tui");
        app.track_draft();
        app.on_change(viz_client::core::Change::Workspace {
            seq: 3,
            changes: vec![WorkspaceChange::DraftUpsert {
                draft: Box::new(Draft {
                    id: thread_draft(thread),
                    target: DraftTarget::Thread { thread },
                    prompt: Prompt::new("stale desktop"),
                    updated_at: 11,
                }),
            }],
        });
        assert_eq!(app.editor.text(), "from desktop + tui");

        let Some(Job::SaveDraft { ticket, .. }) = app.draft_job() else {
            panic!("expected save job");
        };
        // Ack at rev 4; echo at rev 4 is ignored.
        app.on_draft_synced(thread_draft(thread), ticket, 4);
        app.on_change(viz_client::core::Change::Workspace {
            seq: 4,
            changes: vec![WorkspaceChange::DraftUpsert {
                draft: Box::new(Draft {
                    id: thread_draft(thread),
                    target: DraftTarget::Thread { thread },
                    prompt: Prompt::new("old echo"),
                    updated_at: 12,
                }),
            }],
        });
        assert_eq!(app.editor.text(), "from desktop + tui");

        // Newer remote delete at rev 5 clears the open editor.
        app.on_change(viz_client::core::Change::Workspace {
            seq: 5,
            changes: vec![WorkspaceChange::DraftRemoved {
                draft: thread_draft(thread),
            }],
        });
        assert!(app.editor.is_empty());
    }
}
