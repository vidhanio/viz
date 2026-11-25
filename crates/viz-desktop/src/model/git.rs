//! Git workspace state and responsive details layout.

use viz_client::protocol::{
    BranchList, GitDiff, GitDiffTarget, GitHubCheck, GitHubReview, GitStatus, ThreadId,
};

use super::Model;

pub const CARD_WIDTH: f32 = 280.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Density {
    Full,
    Compact,
    Essential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Popup {
    Branch,
    Actions,
    Checks,
    Reviews,
    Scope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    Commit,
    Push,
    PullRequest,
    Restore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchChoiceAction {
    Choose {
        name: String,
        upstream: Option<String>,
        create: bool,
    },
    MoreBranches,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchChoice {
    pub key: String,
    pub title: String,
    pub tag: &'static str,
    pub disabled: bool,
    pub action: BranchChoiceAction,
}

#[derive(Debug, Clone)]
pub struct GitState {
    pub watch: Option<(ThreadId, String)>,
    pub status: Option<GitStatus>,
    pub popup: Option<Popup>,
    pub dialog: Option<Dialog>,
    pub query: String,
    pub branch_highlight: Option<String>,
    pub branches: Option<BranchList>,
    pub branch_choices: Vec<BranchChoice>,
    pub branch_choices_rev: u64,
    pub default_branch: Option<String>,
    pub new_worktree: bool,
    pub remote_base: bool,
    pub target: GitDiffTarget,
    pub diff: Option<GitDiff>,
    pub diff_rev: u64,
    pub diff_error: Option<String>,
    pub preview: Option<GitDiff>,
    pub checks: Option<Vec<GitHubCheck>>,
    pub reviews: Option<Vec<GitHubReview>>,
    pub excluded: std::collections::BTreeSet<String>,
    pub error: Option<String>,
    pub busy: bool,
    pub serial: u64,
    pub branch_request: u64,
    pub diff_request: u64,
    pub overlay_request: u64,
    pub mutation_request: u64,
}

impl Default for GitState {
    fn default() -> Self {
        Self {
            watch: None,
            status: None,
            popup: None,
            dialog: None,
            query: String::new(),
            branch_highlight: None,
            branches: None,
            branch_choices: Vec::new(),
            branch_choices_rev: 0,
            default_branch: None,
            new_worktree: false,
            remote_base: false,
            target: GitDiffTarget::Working,
            diff: None,
            diff_rev: 0,
            diff_error: None,
            preview: None,
            checks: None,
            reviews: None,
            excluded: std::collections::BTreeSet::new(),
            error: None,
            busy: false,
            serial: 0,
            branch_request: 0,
            diff_request: 0,
            overlay_request: 0,
            mutation_request: 0,
        }
    }
}

impl GitState {
    /// Updates [`Self::diff`] and bumps [`Self::diff_rev`] so the docked diff
    /// viewer reconciles only on actual diff transitions.
    pub fn set_diff(&mut self, diff: Option<GitDiff>) {
        self.diff = diff;
        self.diff_rev = self.diff_rev.wrapping_add(1);
    }

    /// Rebuilds [`Self::branch_choices`] from the current branch page, active
    /// checkout branch, search query, and worktree creation toggle.
    pub fn sync_branch_choices(&mut self) {
        let current = self.status.as_ref().and_then(|s| s.branch.as_deref());
        let mut rows = Vec::new();
        if let Some(page) = &self.branches {
            rows.extend(page.branches.iter().map(|branch| {
                let tag = if current == Some(&branch.name) {
                    "current"
                } else if branch.checked_out_elsewhere {
                    "worktree"
                } else if branch.remote {
                    "remote"
                } else if page.default.as_deref() == Some(&branch.name) {
                    "default"
                } else {
                    ""
                };
                BranchChoice {
                    key: format!("branch-{}", branch.name),
                    title: branch.name.clone(),
                    tag,
                    disabled: tag == "current" && !self.new_worktree,
                    action: BranchChoiceAction::Choose {
                        name: branch.name.clone(),
                        upstream: branch.upstream.clone(),
                        create: false,
                    },
                }
            }));
            let name = self.query.split_whitespace().collect::<Vec<_>>().join("-");
            if !name.is_empty() && !page.branches.iter().any(|branch| branch.name == name) {
                rows.push(BranchChoice {
                    key: "create-git-branch".into(),
                    title: format!("Create branch {name}"),
                    tag: "",
                    disabled: false,
                    action: BranchChoiceAction::Choose {
                        name,
                        upstream: None,
                        create: true,
                    },
                });
            }
            if page.next.is_some() {
                rows.push(BranchChoice {
                    key: "git-branch-next".into(),
                    title: "Load more branches".into(),
                    tag: "",
                    disabled: false,
                    action: BranchChoiceAction::MoreBranches,
                });
            }
        }
        if rows != self.branch_choices {
            self.branch_choices = rows;
            self.branch_choices_rev = self.branch_choices_rev.wrapping_add(1);
        }
    }
}

pub fn density(height: f32) -> Density {
    if height >= 540.0 {
        Density::Full
    } else if height >= 420.0 {
        Density::Compact
    } else {
        Density::Essential
    }
}

pub const fn dirty(status: &GitStatus) -> bool {
    status.staged + status.unstaged + status.untracked + status.conflicted > 0
}

pub fn default_branch(model: &Model) -> &str {
    model
        .git
        .default_branch
        .as_deref()
        .or_else(|| {
            model
                .project()
                .and_then(|p| p.settings.base_branch.as_deref())
        })
        .unwrap_or("main")
}
