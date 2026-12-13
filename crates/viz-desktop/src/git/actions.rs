//! Direct Git watch, branch search, and worktree actions on [`Desktop`].

use rune::Tx;
use viz_client::{
    catalog::{Choices, Request},
    protocol::{GitObservation, WorktreeTarget},
};

use crate::{
    app::Desktop,
    state::git::{GitState, Popup},
};

/// Element key of the Git branch picker search input.
pub const GIT_BRANCH_SEARCH: &str = "git-branch-search";

impl Desktop {
    /// Starts showing a checkout whose status is not known yet, or none.
    pub(crate) fn reset_git(&mut self) {
        self.model.git = GitState {
            branches_rev: self.model.git.branches_rev.wrapping_add(1),
            ..GitState::default()
        };
    }

    pub fn git_set_popup(&mut self, popup: Option<Popup>, tx: Option<&mut Tx>) {
        if popup.is_some() {
            self.model.composer.open_picker = None;
        }
        self.model.git.popup = popup;
        self.model.git.error = None;
        if popup == Some(Popup::Branch) {
            self.open_git_branch_picker(tx);
        } else {
            self.model.git.query.clear();
            self.model.git.branch_highlight = None;
            self.model.git.bump_branches_rev();
            self.widgets.git_query.clear();
            self.finish_mutation(tx, true);
        }
    }

    pub fn git_new_worktree(&mut self, tx: &mut Tx) {
        self.model.composer.open_picker = None;
        self.model.git.popup = Some(Popup::Branch);
        self.open_git_branch_picker(Some(tx));
    }

    pub fn git_highlight_branch(&mut self, key: String, tx: &mut Tx) {
        if self.model.git.branch_highlight.as_ref() != Some(&key) {
            self.model.git.branch_highlight = Some(key);
            self.model.git.bump_branches_rev();
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn git_search(&mut self, query: String, tx: &mut Tx) {
        self.model.git.branch_highlight = None;
        self.model.git.query = query;
        self.model.git.branches = None;
        self.model.git.bump_branches_rev();
        self.fetch_git_branches(None);
        self.finish_mutation(Some(tx), true);
    }

    pub fn git_more_branches(&mut self, tx: Option<&mut Tx>) {
        if !self.model.core.catalog().paging()
            && let Some(offset) = self.model.git.branches.as_ref().and_then(|page| page.next)
        {
            self.model.git.bump_branches_rev();
            self.fetch_git_branches(Some(offset));
            self.finish_mutation(tx, true);
        }
    }

    pub fn git_toggle_remote_base(&mut self, tx: &mut Tx) {
        self.model.git.remote_base = !self.model.git.remote_base;
        self.finish_mutation(Some(tx), true);
    }

    pub fn git_choose_branch(
        &mut self,
        name: String,
        upstream: Option<&str>,
        create: bool,
        tx: &mut Tx,
    ) {
        let Some(thread) = self.model.selection.selected().filter(|_| {
            self.model.connected() && !self.model.busy() && !self.model.core.catalog().moving()
        }) else {
            return;
        };
        let remote_base = self.model.git.remote_base;
        self.model.git.popup = None;
        self.model.git.query.clear();
        self.model.git.branch_highlight = None;
        self.widgets.git_query.clear();
        tx.focus_when_shown("draft", false);

        let base = if create {
            self.model
                .git
                .status
                .as_ref()
                .and_then(|status| status.branch.clone())
        } else if remote_base {
            let branches = self
                .model
                .git
                .branches
                .as_ref()
                .map_or(&[][..], |page| page.branches.as_slice());
            let Some(remote) =
                crate::state::git::remote_branch_counterpart(&name, upstream, branches)
            else {
                self.show_toast(
                    tx,
                    format!("No remote branch for {name}"),
                    Some("Turn off Start from remote or pick a tracked branch.".into()),
                    crate::ui::Tone::Neutral,
                );
                self.finish_mutation(Some(tx), true);
                return;
            };
            Some(remote)
        } else {
            Some(name.clone())
        };

        let worktree = WorktreeTarget::New {
            base,
            branch: create.then_some(name),
        };
        self.move_thread(thread, worktree, tx);
    }

    pub(crate) fn on_git_status(&mut self, status: GitObservation, tx: &mut Tx) {
        let status = match status {
            GitObservation::Status(status) => Some(status),
            GitObservation::Stopped => None,
            GitObservation::Failed(error) => {
                self.show_toast(
                    tx,
                    "Git status unavailable",
                    Some(error),
                    crate::ui::Tone::Warning,
                );
                None
            }
        };
        let initial = self.model.git.status.is_none() && status.is_some();
        let branch_changed = self
            .model
            .git
            .status
            .as_ref()
            .and_then(|status| status.branch.as_deref())
            != status.as_ref().and_then(|status| status.branch.as_deref());
        self.model.git.status = status;
        if branch_changed {
            self.model.git.bump_branches_rev();
        }
        if initial {
            self.fetch_git_branches(None);
            if let Some(project) = self.model.project().map(|project| project.path.clone()) {
                self.load_project_checkouts(project);
            }
        }
        self.finish_mutation(Some(tx), true);
    }

    pub(crate) fn load_project_checkouts(&mut self, project: String) {
        self.model
            .cache
            .checkouts
            .remove(&(self.model.core.owner().clone(), project.clone()));
        self.request_catalog(Request::Choices(project, Choices::Both), None);
    }

    fn open_git_branch_picker(&mut self, mut tx: Option<&mut Tx>) {
        self.model.git.query.clear();
        self.model.git.branch_highlight = None;
        self.model.git.branches = None;
        self.model.git.bump_branches_rev();
        self.widgets.git_query.clear();
        if let Some(tx) = tx.as_deref_mut() {
            tx.focus_when_shown(GIT_BRANCH_SEARCH, false);
        }
        self.fetch_git_branches(None);
        self.finish_mutation(tx, true);
    }

    fn fetch_git_branches(&mut self, offset: Option<usize>) {
        if let Some(project) = self.model.project_path().map(str::to_owned) {
            self.request_catalog(
                Request::Choices(project, Choices::Page(self.model.git.query.clone(), offset)),
                None,
            );
        }
    }
}
