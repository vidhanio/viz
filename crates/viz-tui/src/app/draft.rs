//! The editor's text kept as a server draft — for both open threads and
//! not-yet-launched threads — so it survives switching threads, quitting, and
//! moving between desktop and TUI.
//!
//! A thread draft loads into an empty editor on its first snapshot; a
//! pre-launch draft loads for the active project when starting a new thread.
//! Both save shortly after typing stops, on submit, on leave, and before
//! quitting. Slash commands are never saved as drafts.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use viz_client::{
    core::thread_draft,
    protocol::{
        DeleteDraft, Draft, DraftId, DraftLaunch, DraftTarget, Placement, Prompt, SaveDraft,
        ThreadId,
    },
};

use super::{App, Effect, Job};

/// Quiet time after the last edit before saving.
const SAVE_DELAY: Duration = Duration::from_millis(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftSlot {
    Thread(ThreadId),
    Launch(DraftId),
}

#[derive(Debug, Default)]
pub(super) struct DraftSync {
    /// Which server draft the editor currently mirrors.
    slot: Option<DraftSlot>,
    /// The text the server last received for `slot`.
    synced: String,
    /// When to save the editor's text.
    due: Option<Instant>,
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
        if self.draft.slot.is_some() && self.draft_text() != self.draft.synced {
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
            if !self.draft.synced.trim().is_empty() {
                self.effects
                    .push(Effect::Job(Job::DeleteDraft(DeleteDraft { draft: id })));
            }
            self.draft = DraftSync::default();
        }
    }

    /// The request that brings the server's draft up to date, if any.
    pub fn draft_job(&mut self) -> Option<Job> {
        self.draft.due = None;
        let slot = self.draft.slot?;
        let text = self.draft_text();
        if text == self.draft.synced {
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
                    remote_base: false,
                    options: self.settings.options.clone(),
                })),
            ),
        };
        let job = if text.trim().is_empty() {
            Job::DeleteDraft(DeleteDraft { draft: id })
        } else {
            Job::SaveDraft(Box::new(SaveDraft {
                draft: Draft {
                    id,
                    target,
                    prompt: Prompt::new(text.clone()),
                    updated_at: now_ms(),
                },
            }))
        };
        self.draft.synced = text;
        Some(job)
    }

    /// Saves the current draft and empties the editor for the next thread.
    pub(super) fn leave_draft(&mut self) {
        let had_draft = self.draft.slot.is_some();
        self.flush_draft();
        self.draft = DraftSync::default();
        if had_draft {
            self.editor.set_text("");
            self.mentions.clear();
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
            .map(|draft| draft.prompt.display_text())
            .unwrap_or_default();
        self.draft = DraftSync {
            slot: Some(DraftSlot::Thread(thread)),
            synced: saved.clone(),
            due: None,
        };
        if self.editor.is_empty() {
            self.editor.set_text(saved);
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
        let (id, saved) = existing.map_or_else(
            || (DraftId::new(), String::new()),
            |draft| (draft.id, draft.prompt.display_text()),
        );
        self.draft = DraftSync {
            slot: Some(DraftSlot::Launch(id)),
            synced: saved.clone(),
            due: None,
        };
        if self.editor.is_empty() && !saved.is_empty() {
            self.editor.set_text(saved);
        } else if !self.editor.is_empty() {
            self.track_draft();
        }
    }

    fn draft_text(&self) -> String {
        let text = self.editor.text();
        if text.trim_start().starts_with('/') {
            String::new()
        } else {
            text.to_owned()
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::WorkspaceSnapshot;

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
                tasks: Vec::new(),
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
        let Some(Job::SaveDraft(save)) = app.draft_job() else {
            panic!("expected a save");
        };
        assert_eq!(save.draft.prompt.text, "half a thought more");
        assert!(app.draft_due().is_none());

        app.editor.set_text("/diff");
        assert!(
            matches!(app.draft_job(), Some(Job::DeleteDraft(_))),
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
                tasks: Vec::new(),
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
        let Some(Job::SaveDraft(save)) = app.draft_job() else {
            panic!("expected launch draft save");
        };
        assert_eq!(save.draft.id, id);
        assert!(matches!(save.draft.target, DraftTarget::Launch(_)));

        app.clear_launch_draft();
        assert!(matches!(
            app.take_effects().as_slice(),
            [Effect::Job(Job::DeleteDraft(DeleteDraft { draft }))] if *draft == id
        ));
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
            [Effect::Job(Job::SaveDraft(_))]
        ));
    }
}
