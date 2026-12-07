//! `viz project`: registered projects, their branches and worktrees, and the
//! Git status, diff, and files of their checkouts, with or without threads.

use std::{io, path::Path};

use clap::Subcommand;
use clap_complete::ArgValueCandidates;
use viz_client::{
    Client,
    protocol::{
        CreateProject, FileRoot, FileSearchKind, GitCheckout, GitDiff, GitDiffContent,
        GitDiffLineKind, GitFileDiff, GitStatus, ListBranches, ListProjects, ListWorktrees,
        Project, ReadGitDiff, ReadGitStatus, RemoveProject, RemoveWorktree, RenameProject,
        SearchFiles,
    },
};

use crate::{
    complete,
    context::{Context, Exit, WireName as _, WriteText},
    error::{Error, Result},
};

/// A project as the command line names it: its path, name, or ID.
#[derive(Debug, Clone)]
pub struct ProjectRef(String);

impl From<String> for ProjectRef {
    fn from(text: String) -> Self {
        Self(text)
    }
}

impl ProjectRef {
    /// The registered project this names.
    ///
    /// # Errors
    /// [`Error::NoProject`] when none matches.
    pub async fn resolve(&self, client: &Client) -> Result<Project> {
        let projects = client.request(&ListProjects {}).await?.projects;
        projects
            .into_iter()
            .find(|project| {
                project.path == self.0 || project.name == self.0 || project.id.to_string() == self.0
            })
            .ok_or_else(|| Error::NoProject(self.0.clone()))
    }

    /// The registered project's path, which project requests take.
    pub async fn path(&self, client: &Client) -> Result<String> {
        Ok(self.resolve(client).await?.path)
    }

    /// The path of `project`, when one was named.
    pub async fn optional_path(project: Option<Self>, client: &Client) -> Result<Option<String>> {
        match project {
            Some(project) => Ok(Some(project.path(client).await?)),
            None => Ok(None),
        }
    }
}

/// `viz project`.
#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Register a directory as a project.
    Add {
        /// The directory; a relative path is resolved here when the server
        /// shares this machine, and `~` on the server.
        path: String,
        /// Display name; defaults to the directory's name.
        #[arg(long)]
        name: Option<String>,
    },
    /// List registered projects.
    List,
    /// Rename a project.
    Rename {
        #[arg(add = ArgValueCandidates::new(complete::projects))]
        project: ProjectRef,
        name: String,
    },
    /// Unregister a project. Its directory and threads stay.
    Remove {
        #[arg(add = ArgValueCandidates::new(complete::projects))]
        project: ProjectRef,
    },
    /// List the branches a new worktree can start from.
    Branches {
        #[arg(add = ArgValueCandidates::new(complete::projects))]
        project: ProjectRef,
        /// Only branches whose names contain this.
        #[arg(long)]
        query: Option<String>,
        /// At most this many.
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: u16,
    },
    /// List the worktrees of a project's repository and the threads in each.
    Worktrees {
        #[arg(add = ArgValueCandidates::new(complete::projects))]
        project: ProjectRef,
    },
    /// Remove a clean worktree viz created that no thread uses. Its branch
    /// is kept.
    RemoveWorktree {
        /// The worktree's root directory.
        path: String,
        /// Also discard its uncommitted changes and untracked files.
        #[arg(long)]
        force: bool,
    },
    /// Show the branch and changed files of every worktree of a project's
    /// repository, or of one.
    Status {
        #[arg(add = ArgValueCandidates::new(complete::projects))]
        project: ProjectRef,
        /// Only this worktree's root directory.
        #[arg(long)]
        worktree: Option<String>,
    },
    /// Show the staged and unstaged changes of a project's checkout, or of
    /// another of its worktrees.
    Diff {
        #[arg(add = ArgValueCandidates::new(complete::projects))]
        project: ProjectRef,
        /// This worktree's root directory instead of the project's checkout.
        #[arg(long)]
        worktree: Option<String>,
    },
    /// Search a project's files by path.
    Files {
        #[arg(add = ArgValueCandidates::new(complete::projects))]
        project: ProjectRef,
        /// A fuzzy path query; empty lists the first files.
        #[arg(default_value = "")]
        query: String,
        /// At most this many, from 1 to 200.
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: u16,
    },
}

impl ProjectCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Add { path, name } => Self::add(context, path, name).await,
            Self::List => {
                let projects = context.client.request(&ListProjects {}).await?.projects;
                context.print(&projects, |out| {
                    for project in &projects {
                        writeln!(out, "{:<20} {}", project.name, project.path)?;
                    }
                    Ok(())
                })
            }
            Self::Rename { project, name } => Self::rename(context, &project, name).await,
            Self::Remove { project } => {
                let project = project.resolve(&context.client).await?;
                let path = project.path.clone();
                context
                    .client
                    .request(&RemoveProject { project: path })
                    .await?;
                context.print(&project, |out| writeln!(out, "removed {}", project.path))
            }
            Self::Branches {
                project,
                query,
                limit,
            } => Self::branches(context, &project, query, limit).await,
            Self::Worktrees { project } => Self::worktrees(context, &project).await,
            Self::RemoveWorktree { path, force } => {
                context
                    .client
                    .request(&RemoveWorktree {
                        path: path.clone(),
                        force,
                    })
                    .await?;
                context.print(&path, |out| writeln!(out, "removed {path}"))
            }
            Self::Status { project, worktree } => Self::status(context, &project, worktree).await,
            Self::Diff { project, worktree } => {
                let project = project.path(&context.client).await?;
                let diff = context
                    .client
                    .request(&ReadGitDiff {
                        checkout: GitCheckout::Project { project, worktree },
                    })
                    .await?;
                context.print(&diff, |out| diff.write_text(out))
            }
            Self::Files {
                project,
                query,
                limit,
            } => Self::files(context, &project, query, limit).await,
        }
    }

    async fn add(context: &Context, path: String, name: Option<String>) -> Result<Exit> {
        let local = Path::new(&path);
        let path = if context.same_host && local.is_relative() && !path.starts_with('~') {
            let absolute = std::fs::canonicalize(local).map_err(|source| Error::Check {
                path: local.to_owned(),
                source,
            })?;
            absolute.display().to_string()
        } else {
            path
        };
        let project = context
            .client
            .request(&CreateProject { path, name })
            .await?
            .project;
        context.print(&project, |out| {
            writeln!(out, "{}  {}", project.name, project.path)
        })
    }

    async fn rename(context: &Context, project: &ProjectRef, name: String) -> Result<Exit> {
        let path = project.path(&context.client).await?;
        context
            .client
            .request(&RenameProject {
                project: path.clone(),
                name,
            })
            .await?;
        let renamed = ProjectRef(path).resolve(&context.client).await?;
        context.print(&renamed, |out| writeln!(out, "renamed {}", renamed.path))
    }

    async fn branches(
        context: &Context,
        project: &ProjectRef,
        query: Option<String>,
        limit: u16,
    ) -> Result<Exit> {
        let listed = context
            .client
            .request(&ListBranches {
                project: project.path(&context.client).await?,
                query,
                offset: None,
                limit: Some(limit),
            })
            .await?;
        context.print(&listed, |out| {
            for branch in &listed.branches {
                let default = if listed.default.as_ref() == Some(&branch.name) {
                    "  (default)"
                } else {
                    ""
                };
                let elsewhere = if branch.checked_out_elsewhere {
                    "  (checked out elsewhere)"
                } else {
                    ""
                };
                writeln!(out, "{}{default}{elsewhere}", branch.name)?;
            }
            Ok(())
        })
    }

    async fn worktrees(context: &Context, project: &ProjectRef) -> Result<Exit> {
        let worktrees = context
            .client
            .request(&ListWorktrees {
                project: project.path(&context.client).await?,
            })
            .await?
            .worktrees;
        context.print(&worktrees, |out| {
            for worktree in &worktrees {
                let role = match (worktree.main, worktree.managed) {
                    (true, _) => "main",
                    (false, true) => "viz",
                    (false, false) => "other",
                };
                let threads: Vec<_> = worktree.threads.iter().map(ToString::to_string).collect();
                writeln!(
                    out,
                    "{}  {}  [{role}]  {}",
                    worktree.path,
                    worktree.branch.as_deref().unwrap_or("(detached)"),
                    threads.join(" ")
                )?;
            }
            Ok(())
        })
    }

    async fn status(
        context: &Context,
        project: &ProjectRef,
        worktree: Option<String>,
    ) -> Result<Exit> {
        let project = project.path(&context.client).await?;
        let worktrees = match worktree {
            Some(worktree) => vec![worktree],
            None => context
                .client
                .request(&ListWorktrees {
                    project: project.clone(),
                })
                .await?
                .worktrees
                .into_iter()
                .map(|worktree| worktree.path)
                .collect(),
        };
        let mut statuses = Vec::with_capacity(worktrees.len());
        for worktree in worktrees {
            let checkout = GitCheckout::Project {
                project: project.clone(),
                worktree: Some(worktree),
            };
            statuses.push(context.client.request(&ReadGitStatus { checkout }).await?);
        }
        context.print(&statuses, |out| {
            for status in &statuses {
                status.write_text(out)?;
            }
            Ok(())
        })
    }

    async fn files(
        context: &Context,
        project: &ProjectRef,
        query: String,
        limit: u16,
    ) -> Result<Exit> {
        let files = context
            .client
            .request(&SearchFiles {
                root: FileRoot::Project {
                    project: project.path(&context.client).await?,
                },
                query,
                limit: Some(limit),
            })
            .await?
            .files;
        context.print(&files, |out| {
            for file in &files {
                let slash = match file.kind {
                    FileSearchKind::Directory => "/",
                    FileSearchKind::File => "",
                };
                writeln!(out, "{}{slash}", file.path)?;
            }
            Ok(())
        })
    }
}

impl WriteText for GitStatus {
    /// The checkout's branch, then its changed files, one per line.
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let branch = self.branch.as_deref().unwrap_or("(detached)");
        let changes = &self.changes;
        writeln!(
            out,
            "{}  {branch}  +{} -{}",
            self.checkout, changes.stats.added, changes.stats.removed
        )?;
        for (stage, files) in [("staged", &changes.staged), ("unstaged", &changes.unstaged)] {
            for file in files {
                // A deleted file has only its old path.
                let path = file
                    .new_path
                    .as_deref()
                    .or(file.old_path.as_deref())
                    .unwrap_or_default();
                writeln!(out, "  {stage:<8} {:<12} {path}", file.kind.wire_name())?;
            }
        }
        if changes.incomplete {
            writeln!(out, "  (more changes than shown)")?;
        }
        Ok(())
    }
}

impl WriteText for GitDiff {
    /// Unified diffs, staged changes first.
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        for (stage, files) in [("staged", &self.staged), ("unstaged", &self.unstaged)] {
            for file in files {
                writeln!(out, "# {stage}")?;
                file.write_text(out)?;
            }
        }
        if self.truncated {
            writeln!(out, "# (diff cut short)")?;
        }
        Ok(())
    }
}

impl WriteText for GitFileDiff {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let old = self.file.old_path.as_deref().unwrap_or("/dev/null");
        let new = self.file.new_path.as_deref().unwrap_or("/dev/null");
        writeln!(out, "--- {old}\n+++ {new}")?;
        let hunks = match &self.content {
            GitDiffContent::Text(hunks) => hunks,
            GitDiffContent::Binary => return writeln!(out, "(binary)"),
            GitDiffContent::Submodule => return writeln!(out, "(submodule)"),
            GitDiffContent::Unavailable => return writeln!(out, "(no text diff)"),
        };
        for hunk in hunks {
            writeln!(
                out,
                "@@ -{},{} +{},{} @@",
                hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len
            )?;
            for (kind, text) in &hunk.lines {
                let sign = match kind {
                    GitDiffLineKind::Context => ' ',
                    GitDiffLineKind::Add => '+',
                    GitDiffLineKind::Remove => '-',
                };
                write!(out, "{sign}{text}")?;
                if !text.ends_with('\n') {
                    writeln!(out, "\n\\ No newline at end of file")?;
                }
            }
        }
        Ok(())
    }
}
