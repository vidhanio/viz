use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use clap::{Args, Subcommand};
use clap_complete::ArgValueCompleter;
use serde::Serialize;
use viz_protocol::{GitTarget, Request, Response, ThreadId, WorkspaceSnapshot};

use crate::{
    completers::Value as CompletionValue,
    context::Context,
    error::{Error, Exit, Result},
    output::Text,
};
#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// List repositories carried by threads and pinned in config.
    List,
    /// Show working-tree status for a thread or checkout path.
    Status {
        #[command(flatten)]
        target: TargetArgs,
    },
    /// Print a unified diff for a thread or checkout path.
    Diff(DiffArgs),
}
impl RepoCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::List => Self::list(context).await,
            Self::Status { target } => Self::status(context, target).await,
            Self::Diff(args) => Self::diff(context, args).await,
        }
    }

    async fn list(context: &Context) -> Result<Exit> {
        let snapshot = context.snapshot().await?;
        let repos = RepoSummary::list(&snapshot);
        context.print(repos.as_slice())?;
        Ok(Exit::Success)
    }

    async fn status(context: &Context, args: TargetArgs) -> Result<Exit> {
        let target = args.target(context)?;
        let response = context.request(Request::GitStatus { target }).await?;
        let Response::GitStatus(status) = response else {
            return Err(Error::unexpected("git.status", &response));
        };
        context.print(&status)?;
        Ok(Exit::Success)
    }

    async fn diff(context: &Context, args: DiffArgs) -> Result<Exit> {
        let target = args.target.target(context)?;
        let response = context
            .request(Request::GitDiff {
                target,
                path: args.path,
            })
            .await?;
        let Response::GitDiff(diff) = response else {
            return Err(Error::unexpected("git.diff", &response));
        };
        context.print(&diff)?;
        Ok(Exit::Success)
    }
}
/// A positional thread ID or checkout path.
#[derive(Debug, Args)]
pub struct TargetArgs {
    /// Thread ID or directory; defaults to the current directory.
    #[arg(add = ArgValueCompleter::new(CompletionValue::Thread))]
    target: Option<String>,
}
impl TargetArgs {
    fn target(&self, context: &Context) -> Result<GitTarget> {
        if let Some(raw) = &self.target {
            if let Ok(thread_id) = raw.parse::<ThreadId>() {
                return Ok(GitTarget::Thread { thread_id });
            }
            return Ok(GitTarget::Path {
                path: context.resolve_path(Some(Path::new(raw)))?,
            });
        }
        Ok(GitTarget::Path {
            path: context.resolve_path(None)?,
        })
    }
}
/// `viz repo diff` options.
#[derive(Debug, Args)]
pub struct DiffArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Limit the diff to this repository-relative path.
    #[arg(long)]
    path: Option<String>,
}
/// One derived repository row.
#[derive(Debug, Serialize)]
struct RepoSummary {
    repo: String,
    pinned: bool,
    thread_count: usize,
}
impl RepoSummary {
    fn list(snapshot: &WorkspaceSnapshot) -> Vec<Self> {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for thread in &snapshot.threads {
            *counts.entry(thread.repo.as_str()).or_default() += 1;
        }
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut repos = Vec::new();
        for pinned in &snapshot.pinned_repos {
            if seen.insert(pinned.as_str()) {
                repos.push(Self {
                    repo: pinned.clone(),
                    pinned: true,
                    thread_count: counts.get(pinned.as_str()).copied().unwrap_or(0),
                });
            }
        }
        for (repo, thread_count) in counts {
            if !seen.contains(repo) {
                repos.push(Self {
                    repo: repo.to_owned(),
                    pinned: false,
                    thread_count,
                });
            }
        }
        repos
    }
}
impl Text for RepoSummary {
    fn write_text(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        let pinned = if self.pinned { "  (pinned)" } else { "" };
        writeln!(out, "{}  {} threads{pinned}", self.repo, self.thread_count)
    }
}
