//! Git workspace state and responsive details layout.

use viz_client::protocol::{BranchList, GitStatus, ThreadId};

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

#[derive(Debug, Clone, Default)]
pub struct GitState {
    pub watch: Option<(ThreadId, String)>,
    pub status: Option<GitStatus>,
    pub popup: Option<Popup>,
    pub query: String,
    pub branch_highlight: Option<String>,
    pub branches: Option<BranchList>,
    pub branch_choices: Vec<BranchChoice>,
    pub branch_choices_rev: u64,
    pub remote_base: bool,
    pub error: Option<String>,
    pub generation: Option<super::Ticket>,
    pub branch_request: Option<super::Ticket>,
    pub mutation_request: Option<super::Ticket>,
}

impl GitState {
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
                    disabled: false,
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
