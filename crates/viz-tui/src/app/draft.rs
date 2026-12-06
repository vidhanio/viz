//! The editor's text kept as a server draft, for open threads and for
//! threads not yet launched, so it survives switching threads and quitting
//! and follows edits made in another client.
//!
//! [`DraftSync`] decides when to load, show, and save; this module chooses
//! which draft the editor holds and carries out those steps. A thread's draft
//! opens with its first snapshot; a launch draft is the newest one for the
//! active project. Edits save shortly after typing stops, on submit, on
//! leave, and before quitting. Slash commands are never saved.

use std::time::{Duration, Instant};

use viz_client::{
    core::{DraftAction, DraftSync, Ticket, codec, thread_draft},
    protocol::{DraftBody, DraftId, DraftLaunch, DraftTarget, Prompt, ThreadId},
    time::now_ms,
};

use super::{App, Effect, Job};

/// Quiet time after the last edit before saving.
const SAVE_DELAY: Duration = Duration::from_millis(350);

/// What a draft read or write came back with.
#[derive(Debug)]
pub enum DraftOutcome {
    Read {
        draft: DraftId,
        body: Option<DraftBody>,
    },
    Saved {
        draft: DraftId,
        ticket: Ticket,
        revision: u64,
    },
    /// The write was rejected; the next save retries it.
    Failed {
        draft: DraftId,
        ticket: Ticket,
        action: &'static str,
        error: String,
    },
}

#[derive(Debug, Default)]
pub(super) struct DraftState {
    sync: DraftSync,
    /// Values supplied by the open launch draft. Local picker and CLI
    /// choices take precedence when a new revision arrives.
    pub(super) inherited: DraftLaunch,
    /// When to save the editor's text.
    due: Option<Instant>,
}

impl App {
    /// When the editor's text should be saved, if it changed.
    pub const fn draft_due(&self) -> Option<Instant> {
        self.draft.due
    }

    /// Schedules a save after the editor's text changed.
    pub fn track_draft(&mut self) {
        if self.draft.sync.open_id().is_none() && self.thread.is_none() {
            self.open_draft(DraftId::new());
        }
        self.draft.due = (!self.is_slash_command()).then(|| Instant::now() + SAVE_DELAY);
    }

    /// Saves the editor's text now if it differs from the server's.
    pub fn flush_draft(&mut self) {
        if let Some(job) = self.draft_job() {
            self.effects.push(Effect::Job(job));
        }
    }

    /// The write that brings the server's draft up to date, if any.
    pub fn draft_job(&mut self) -> Option<Job> {
        self.draft.due = None;
        if self.is_slash_command() {
            return None;
        }
        let id = self.draft.sync.open_id()?;
        let target = match self.thread {
            Some(thread) => DraftTarget::Thread { thread },
            None => DraftTarget::Launch(Box::new(self.settings.draft())),
        };
        debug_assert!(self.thread.is_none_or(|thread| thread_draft(thread) == id));
        let current = self.draft_prompt();
        match self.draft.sync.save(&current, target, now_ms())? {
            DraftAction::Write(write) => Some(Job::WriteDraft(write)),
            DraftAction::Read(_) | DraftAction::Show(_) => None,
        }
    }

    /// Deletes the launch draft once its thread has launched.
    pub(super) fn clear_launch_draft(&mut self) {
        if self.thread.is_none()
            && let Some(id) = self.draft.sync.open_id()
        {
            let write = self.draft.sync.write(id, None);
            self.draft.sync.close();
            self.draft.due = None;
            self.draft.inherited = DraftLaunch::default();
            self.effects.push(Effect::Job(Job::WriteDraft(write)));
        }
    }

    /// Saves the current draft and empties the editor for the next one.
    pub(super) fn leave_draft(&mut self) {
        if self.draft.sync.open_id().is_none() {
            return;
        }
        self.flush_draft();
        self.draft.sync.close();
        self.draft.due = None;
        self.draft.inherited = DraftLaunch::default();
        self.editor.set_text("");
        self.attachments.clear();
        self.completion = None;
    }

    /// Opens `thread`'s draft on its first snapshot. An editor already
    /// holding text keeps it and saves it over the server's.
    pub(super) fn load_draft(&mut self, thread: ThreadId) {
        let id = thread_draft(thread);
        if self.draft.sync.open_id() != Some(id) {
            self.open_draft(id);
        }
    }

    /// Opens the newest launch draft for the active project, or a new one.
    pub(super) fn load_launch_draft(&mut self) {
        if self.thread.is_some() || self.draft.sync.open_id().is_some() {
            return;
        }
        let project = self.settings.project.as_deref();
        let newest = self
            .workspace
            .iter()
            .flat_map(viz_client::workspace::WorkspaceReplica::draft_summaries)
            .filter_map(|summary| match &summary.target {
                DraftTarget::Launch(launch) if launch.placement.project.as_deref() == project => {
                    Some((summary.updated_at, summary.id, (**launch).clone()))
                }
                _ => None,
            })
            .max_by_key(|(updated_at, ..)| *updated_at);
        match newest {
            Some((_, id, launch)) => {
                self.adopt_launch(launch);
                self.open_draft(id);
            }
            None => self.open_draft(DraftId::new()),
        }
    }

    /// Follows the workspace directory after a snapshot or a change.
    pub(super) fn on_directory(&mut self) {
        if self.draft.sync.open_id().is_none() {
            self.load_launch_draft();
            return;
        }
        let Some(workspace) = &self.workspace else {
            return;
        };
        let action = self.draft.sync.directory(workspace, &self.draft_prompt());
        self.act(action);
    }

    pub(super) fn on_draft(&mut self, outcome: DraftOutcome) {
        let current = self.draft_prompt();
        let action = match outcome {
            DraftOutcome::Read { draft, body } => self.draft.sync.loaded(draft, body, &current),
            DraftOutcome::Saved {
                draft,
                ticket,
                revision,
            } => self.draft.sync.saved(draft, ticket, revision, &current),
            DraftOutcome::Failed {
                draft,
                ticket,
                action,
                error,
            } => {
                if self.draft.sync.failed(draft, ticket) {
                    self.on_failed(action, &error);
                }
                None
            }
        };
        self.act(action);
    }

    /// Sends unacknowledged writes again on a new connection.
    pub(crate) fn retry_draft_writes(&mut self) {
        let writes: Vec<_> = self.draft.sync.reconnect().collect();
        for action in writes {
            self.act(Some(action));
        }
    }

    fn open_draft(&mut self, id: DraftId) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        let action = self.draft.sync.open(id, workspace, &self.draft_prompt());
        self.act(action);
    }

    fn act(&mut self, action: Option<DraftAction>) {
        match action {
            Some(DraftAction::Read(draft)) => self.effects.push(Effect::Job(Job::ReadDraft(draft))),
            Some(DraftAction::Write(write)) => {
                self.effects.push(Effect::Job(Job::WriteDraft(write)));
            }
            Some(DraftAction::Show(prompt)) => {
                if self.thread.is_none()
                    && let Some(DraftTarget::Launch(launch)) = self
                        .draft
                        .sync
                        .open_id()
                        .and_then(|id| self.workspace.as_ref()?.draft_summary(id))
                        .map(|summary| summary.target.clone())
                {
                    self.adopt_launch(*launch);
                }
                self.editor.set_draft(codec::decode(&prompt));
                self.completion = None;
            }
            None => {}
        }
    }

    /// Takes a launch draft's settings for fields the user has not set, so a
    /// draft started elsewhere launches where it was meant to and is saved
    /// back unchanged. Explicit settings (command-line flags, or a choice
    /// made here) win.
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
        settings.remote_base =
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

    fn is_slash_command(&self) -> bool {
        self.editor.text().trim_start().starts_with('/')
    }

    fn draft_prompt(&self) -> Prompt {
        codec::encode(&self.editor.draft())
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
