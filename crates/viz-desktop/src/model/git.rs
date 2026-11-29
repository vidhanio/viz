//! Git workspace state and responsive details layout.

use viz_client::protocol::{BranchList, GitBranch, GitStatus, ThreadId};

pub const CARD_WIDTH: f32 = 280.0;

/// Resolves the remote tracking counterpart for `name` using known `GitBranch`
/// metadata. Never fabricates an unverified `origin/...` ref or treats a local
/// branch containing `/` (such as `feature/topic`) as remote.
#[must_use]
pub fn remote_branch_counterpart(
    name: &str,
    upstream: Option<&str>,
    branches: &[GitBranch],
) -> Option<String> {
    if let Some(branch) = branches.iter().find(|branch| branch.name == name) {
        if branch.remote {
            return Some(branch.name.clone());
        }
        if let Some(tracked) = branch.upstream.as_deref() {
            return Some(tracked.to_owned());
        }
    }
    if let Some(tracked) = upstream {
        return Some(tracked.to_owned());
    }
    let origin_candidate = format!("origin/{name}");
    if let Some(remote) = branches
        .iter()
        .find(|branch| branch.remote && branch.name == origin_candidate)
    {
        return Some(remote.name.clone());
    }
    let suffix = format!("/{name}");
    let mut matching = branches
        .iter()
        .filter(|branch| branch.remote && branch.name.ends_with(&suffix));
    let first = matching.next()?;
    matching.next().is_none().then(|| first.name.clone())
}

/// Resolves the local branch corresponding to `name` when switching off
/// remote-base mode.
#[must_use]
pub fn local_branch_counterpart(name: &str, branches: &[GitBranch]) -> String {
    if let Some(local) = branches
        .iter()
        .find(|branch| !branch.remote && branch.name == name)
    {
        return local.name.clone();
    }
    if let Some(local) = branches
        .iter()
        .find(|branch| !branch.remote && branch.upstream.as_deref() == Some(name))
    {
        return local.name.clone();
    }
    if let Some((_, short)) = name.split_once('/')
        && let Some(local) = branches
            .iter()
            .find(|branch| !branch.remote && branch.name == short)
    {
        return local.name.clone();
    }
    name.to_owned()
}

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
    /// Bumped whenever the branch list, query, or current branch changes so
    /// virtualized rows re-measure.
    pub branches_rev: u64,
    pub remote_base: bool,
    pub error: Option<String>,
    pub generation: Option<super::Ticket>,
    pub branch_request: Option<super::Ticket>,
    pub mutation_request: Option<super::Ticket>,
}

impl GitState {
    /// Marks the branch picker rows dirty for virtual list invalidation.
    pub const fn bump_branches_rev(&mut self) {
        self.branches_rev = self.branches_rev.wrapping_add(1);
    }

    /// Normalized candidate branch name when [`Self::query`] does not match an
    /// existing ref on the current page.
    fn create_branch_name(&self, page: &BranchList) -> Option<String> {
        let name = self.query.split_whitespace().collect::<Vec<_>>().join("-");
        (!name.is_empty() && !page.branches.iter().any(|branch| branch.name == name))
            .then_some(name)
    }

    /// Number of derived rows in the branch picker (refs + optional create +
    /// optional load-more).
    #[must_use]
    pub fn branch_choice_count(&self) -> usize {
        let Some(page) = &self.branches else {
            return 0;
        };
        page.branches.len()
            + usize::from(self.create_branch_name(page).is_some())
            + usize::from(page.next.is_some())
    }

    /// Stable element key of derived branch choice `index`.
    #[must_use]
    pub fn branch_choice_key(&self, index: usize) -> Option<String> {
        let page = self.branches.as_ref()?;
        if let Some(branch) = page.branches.get(index) {
            return Some(format!("branch-{}", branch.name));
        }
        let mut cursor = page.branches.len();
        if self.create_branch_name(page).is_some() {
            if index == cursor {
                return Some("create-git-branch".to_owned());
            }
            cursor += 1;
        }
        if page.next.is_some() && index == cursor {
            return Some("git-branch-next".to_owned());
        }
        None
    }

    /// Derives branch choice `index` directly from the paged ref list, current
    /// checkout branch, and search query without caching a duplicate vector.
    #[must_use]
    pub fn branch_choice(&self, index: usize) -> Option<BranchChoice> {
        let page = self.branches.as_ref()?;
        if let Some(branch) = page.branches.get(index) {
            let current = self.status.as_ref().and_then(|s| s.branch.as_deref());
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
            return Some(BranchChoice {
                key: format!("branch-{}", branch.name),
                title: branch.name.clone(),
                tag,
                action: BranchChoiceAction::Choose {
                    name: branch.name.clone(),
                    upstream: branch.upstream.clone(),
                    create: false,
                },
            });
        }
        let mut cursor = page.branches.len();
        if let Some(name) = self.create_branch_name(page) {
            if index == cursor {
                return Some(BranchChoice {
                    key: "create-git-branch".into(),
                    title: format!("Create branch {name}"),
                    tag: "",
                    action: BranchChoiceAction::Choose {
                        name,
                        upstream: None,
                        create: true,
                    },
                });
            }
            cursor += 1;
        }
        if page.next.is_some() && index == cursor {
            return Some(BranchChoice {
                key: "git-branch-next".into(),
                title: "Load more branches".into(),
                tag: "",
                action: BranchChoiceAction::MoreBranches,
            });
        }
        None
    }

    /// Key of the row Enter picks: the highlighted row, else the first.
    ///
    /// With no highlight the first Enter after opening the picker did
    /// nothing, though the search field already narrowed to one ref.
    #[must_use]
    pub fn branch_target_key(&self) -> Option<String> {
        self.branch_highlight
            .clone()
            .filter(|key| self.has_branch_choice_key(key))
            .or_else(|| self.branch_choice_key(0))
    }

    /// Returns whether any derived branch choice currently has `key`.
    #[must_use]
    pub fn has_branch_choice_key(&self, key: &str) -> bool {
        (0..self.branch_choice_count())
            .any(|idx| self.branch_choice_key(idx).as_deref() == Some(key))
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
