use std::collections::{BTreeMap, BTreeSet};

use clap::Subcommand;
use serde::Serialize;
use viz_protocol::WorkspaceSnapshot;

use crate::{
    context::Context,
    error::{Exit, Result},
    output::Text,
};
#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// List repositories carried by threads and pinned in config.
    List,
}
impl RepoCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::List => Self::list(context).await,
        }
    }

    async fn list(context: &Context) -> Result<Exit> {
        let snapshot = context.snapshot().await?;
        let repos = RepoSummary::list(&snapshot);
        context.print(repos.as_slice())?;
        Ok(Exit::Success)
    }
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
