//! Tool records, projects, worktrees, and harness catalogs.

use serde::{Deserialize, Serialize};

use super::ConfigOption;

/// Context window usage reported by an ACP runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct ContextUsage {
    /// Tokens currently in context.
    pub used: u64,
    /// Context window size in tokens.
    pub size: u64,
}

/// A working directory shared by a group of threads.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Project {
    /// Stable managed id.
    pub id: crate::ProjectId,
    /// Display name.
    pub name: String,
    /// Absolute directory path.
    pub path: String,
    pub head: CheckoutHead,
}

/// Last HEAD observation for a project or linked worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutHead {
    #[default]
    Pending,
    Unavailable(String),
    Directory,
    Git {
        branch: Option<String>,
    },
}

impl CheckoutHead {
    #[must_use]
    pub const fn is_git(&self) -> bool {
        matches!(self, Self::Git { .. })
    }

    #[must_use]
    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::Git { branch } => branch.as_deref(),
            Self::Pending | Self::Directory | Self::Unavailable(_) => None,
        }
    }
}

/// A linked Git worktree a thread runs in.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ThreadWorktree {
    /// Absolute path of the worktree root.
    pub path: String,
    pub head: CheckoutHead,
}

/// Where in a project's Git repository a thread runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorktreeTarget {
    /// The project's own checkout.
    Local,
    /// A new linked worktree on a new branch.
    New {
        /// Branch, remote-tracking branch or commit to start from; defaults
        /// to the project's base branch, else the source checkout's HEAD.
        base: Option<String>,
        /// New branch name; defaults to `viz/` and a slug of the thread title.
        branch: Option<String>,
    },
    /// An existing linked worktree of the project's repository.
    Existing {
        /// Absolute path of the worktree root.
        path: String,
    },
}

/// Icon family representing a configured ACP runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HarnessIcon {
    Claude,
    Codex,
    Gemini,
    Omp,
    Pi,
    Acp,
}

/// Implementation identity reported by an ACP harness during initialization.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AgentInfo {
    /// Programmatic harness name.
    pub name: String,
    /// Harness version string.
    pub version: String,
    /// Optional human-readable display title.
    pub title: Option<String>,
}

/// A configured ACP runner.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Harness {
    /// Configuration key used to select this harness.
    pub id: String,
    /// Display name shown to the user.
    pub name: String,
    /// Whether this is the server default.
    pub default: bool,
    /// Which mark to show for this harness.
    pub icon: HarnessIcon,
    /// Implementation identity reported during ACP initialization, when known.
    pub agent_info: Option<AgentInfo>,
    /// Session options advertised the last time the runner reported them:
    /// models with their groups and each model's thinking levels, then other
    /// options such as speed.
    pub options: Vec<ConfigOption>,
    /// The commands its latest session offered.
    pub commands: Vec<crate::SlashCommand>,
}
