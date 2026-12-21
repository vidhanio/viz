//! Workspace workflow state: full-text search, subscription usage, thread
//! management dialogs, worktree/fork flows, and workflow async completions.

mod flow;
mod focus;
mod git;
#[cfg(test)]
mod tests;
mod thread;

use std::collections::BTreeSet;

use viz_app::{
    EnvId, FleetState, ThreadKey,
    actions::ActionContext,
    protocol::{EntryId, ThreadStatus},
};

use crate::{
    dialog::{Dialog, SelectDialog, WorkflowChoice},
    effect::MetadataChange,
    msg::Msg,
};

/// One search hit awaiting scroll/focus inside its thread transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFocus {
    pub key: ThreadKey,
    pub entry_id: EntryId,
    pub entry_seq: i64,
    pub history_requested: bool,
}

/// Which Git listing a workflow requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitKind {
    Worktrees,
    Branches,
}

/// What the workflow will do with a Git listing result.
#[derive(Debug, Clone)]
pub enum GitOrigin {
    NewThread,
    WorktreePicker,
}

/// In-flight `git.worktrees` or `git.branches` request identity.
#[derive(Debug, Clone)]
pub struct PendingGit {
    pub request_id: u64,
    pub kind: GitKind,
    pub origin: GitOrigin,
    pub env: EnvId,
    pub path: String,
}

/// Per-app state for W5.4 workflows.
#[derive(Debug, Default)]
pub struct WorkflowState {
    pub focus: Option<PendingFocus>,
    pub git_next: u64,
    pub pending_git: Option<PendingGit>,
    pub unread_clearing: BTreeSet<ThreadKey>,
}

impl super::App {
    #[must_use]
    pub(crate) fn action_context(&self, fleet: &FleetState) -> ActionContext {
        let active = self.active();
        let summary = active.and_then(|key| {
            fleet
                .thread(key)
                .map(|view| &view.detail().summary)
                .or_else(|| fleet.summary(key))
        });
        let key = active.cloned();
        ActionContext {
            has_thread: key.is_some(),
            thread_working: key
                .as_ref()
                .is_some_and(|key| Self::busy_thread(key, fleet)),
            has_question: key.as_ref().is_some_and(|key| {
                fleet
                    .thread(key)
                    .is_some_and(|view| view.detail().pending_question.is_some())
            }),
            thread_archived: summary.is_some_and(|summary| summary.archived),
            thread_unread: summary.is_some_and(|summary| summary.unread),
            has_attachments: !self.draft_attachments.is_empty(),
            has_tabs: !self.tabs.is_empty(),
            has_active_tab: self.active().is_some(),
            multiple_tabs: self.tabs.len() > 1,
            multi_env: fleet.envs().len() > 1,
        }
    }

    fn busy_thread(key: &ThreadKey, fleet: &FleetState) -> bool {
        let status = fleet
            .thread(key)
            .map(|view| view.detail().summary.status)
            .or_else(|| fleet.summary(key).map(|summary| summary.status));
        status.is_some_and(|status| {
            matches!(
                status,
                ThreadStatus::Working | ThreadStatus::Steering | ThreadStatus::WaitingQuestion
            )
        }) || fleet
            .thread(key)
            .is_some_and(|view| view.detail().running_turn.is_some())
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only workflow completion variants are handled here; other messages stay in App::reduce"
    )]
    pub(crate) fn dialog_results(
        &mut self,
        msg: Msg,
        fleet: &FleetState,
    ) -> Option<Vec<crate::Effect>> {
        match msg {
            Msg::SearchResults { request_id, result } => {
                Some(self.search_results(request_id, result))
            }
            Msg::UsageRefreshed { result } => Some(self.usage_refreshed(result)),
            Msg::MetadataUpdated {
                key,
                change,
                result,
            } => Some(self.metadata_updated(&key, &change, result, fleet)),
            Msg::ThreadDeleted { key, result } => Some(self.thread_deleted(key, result, fleet)),
            Msg::Forked { result } => Some(self.forked(result, fleet)),
            Msg::WorktreesLoaded { request_id, result } => {
                Some(self.worktrees_loaded(request_id, result, fleet))
            }
            Msg::BranchesLoaded { request_id, result } => {
                Some(self.branches_loaded(request_id, result, fleet))
            }
            _ => None,
        }
    }

    pub(crate) fn replace_dialog_workflow(
        &mut self,
        title: &'static str,
        items: Vec<crate::dialog::Item<WorkflowChoice>>,
    ) {
        self.dialogs.pop();
        self.dialogs
            .push(Dialog::Workflow(SelectDialog::new(title, items)));
    }

    pub(crate) fn fail_current_prompt(&mut self, message: impl Into<String>) {
        if let Some(Dialog::Prompt(prompt)) = self.dialogs.current() {
            prompt.fail(message);
        }
    }

    pub(crate) fn complete_metadata_notice(&mut self, change: &MetadataChange) {
        match change {
            MetadataChange::Rename { .. } => self.notice = "thread renamed".into(),
            MetadataChange::Archive => self.notice = "thread archived".into(),
            MetadataChange::Unarchive => self.notice = "thread unarchived".into(),
            MetadataChange::SetUnread(true) => self.notice = "marked unread".into(),
            MetadataChange::SetUnread(false) => self.notice = "marked read".into(),
            MetadataChange::AutoRead => {}
        }
    }

    pub(crate) const fn metadata_error_label(change: &MetadataChange) -> &'static str {
        match change {
            MetadataChange::Rename { .. } => "rename",
            MetadataChange::Archive => "archive",
            MetadataChange::Unarchive => "unarchive",
            MetadataChange::SetUnread(_) | MetadataChange::AutoRead => "unread",
        }
    }
}
