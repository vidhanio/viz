//! The editor's text kept as the thread's server draft, so it survives
//! switching threads, quitting, and moving to another client.
//!
//! The draft loads into an empty editor when the thread's first snapshot
//! arrives, then saves a moment after typing stops, at once on submit and when
//! leaving the thread, and before quitting. Slash commands are not drafts. A
//! thread not launched yet has no server draft.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use viz_client::{
    core::thread_draft,
    protocol::{DeleteDraft, Draft, DraftTarget, Prompt, SaveDraft, ThreadId},
};

use super::{App, Effect, Job};

/// Quiet time after the last edit before saving.
const SAVE_DELAY: Duration = Duration::from_millis(600);

#[derive(Debug, Default)]
pub(super) struct DraftSync {
    /// The thread whose server draft the editor holds.
    loaded: Option<ThreadId>,
    /// The text the server last received for `loaded`.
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
        if self.draft.loaded.is_some() && self.draft_text() != self.draft.synced {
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

    /// The request that brings the server's draft up to date, if any.
    pub fn draft_job(&mut self) -> Option<Job> {
        self.draft.due = None;
        let thread = self.draft.loaded?;
        let text = self.draft_text();
        if text == self.draft.synced {
            return None;
        }
        let id = thread_draft(thread);
        let job = if text.trim().is_empty() {
            Job::DeleteDraft(DeleteDraft { draft: id })
        } else {
            Job::SaveDraft(Box::new(SaveDraft {
                draft: Draft {
                    id,
                    target: DraftTarget::Thread { thread },
                    prompt: Prompt::new(text.clone()),
                    updated_at: now_ms(),
                },
            }))
        };
        self.draft.synced = text;
        Some(job)
    }

    /// Saves the current thread's draft and empties the editor for the next.
    pub(super) fn leave_draft(&mut self) {
        let had_draft = self.draft.loaded.is_some();
        self.flush_draft();
        self.draft = DraftSync::default();
        if had_draft {
            self.editor.set_text("");
            self.mentions.clear();
            self.completion = None;
        }
    }

    /// Takes up `thread`'s server draft on its first snapshot; an editor
    /// already holding text keeps it, and saves it over the server's.
    pub(super) fn load_draft(&mut self, thread: ThreadId) {
        if self.draft.loaded == Some(thread) {
            return;
        }
        let saved = self
            .workspace
            .as_ref()
            .and_then(|workspace| {
                workspace.drafts.iter().find(|draft| {
                    matches!(draft.target, DraftTarget::Thread { thread: target } if target == thread)
                })
            })
            .map(|draft| draft.prompt.display_text())
            .unwrap_or_default();
        self.draft = DraftSync {
            loaded: Some(thread),
            synced: saved.clone(),
            due: None,
        };
        if self.editor.is_empty() {
            self.editor.set_text(saved);
        } else {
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
        app.workspace = Some(WorkspaceSnapshot {
            projects: Vec::new(),
            threads: Vec::new(),
            tasks: Vec::new(),
            drafts: vec![Draft {
                id: thread_draft(thread),
                target: DraftTarget::Thread { thread },
                prompt: Prompt::new(text),
                updated_at: 0,
            }],
        });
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
