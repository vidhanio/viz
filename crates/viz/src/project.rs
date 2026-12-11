//! `viz project`: registered projects, their branches and worktrees, and the
//! Git status, diff, and files of their checkouts, with or without threads.

use std::{future::ready, io, path::Path};

use clap::{Args, Subcommand};
use viz_client::{
    Client,
    protocol::{
        BranchList, CreateProject, Empty, FileList, FileRoot, FileSearchKind, GitCheckout, GitDiff,
        GitDiffContent, GitDiffLineKind, GitFileDiff, GitStatus, ListBranches, ListProjects,
        ListWorktrees, Project, ProjectList, ProjectResult, ReadGitDiff, ReadGitStatus,
        RemoveProject, RemoveWorktree, RenameProject, SearchFiles, WorktreeList,
    },
};

use crate::{
    context::{Context, Exit, WireName as _, WriteText},
    error::{Error, Result},
    operation::{Leaf, ProjectOperation},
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
    /// Rename a project.
    Rename { project: ProjectRef, name: String },
    /// Unregister a project. Its directory and threads stay.
    Remove { project: ProjectRef },
    /// Show the branch and changed files of every worktree of a project's
    /// repository, or of one.
    Status {
        project: ProjectRef,
        /// Only this worktree's root directory.
        #[arg(long)]
        worktree: Option<String>,
    },
    #[command(flatten)]
    Operation(ProjectOperation),
}

impl ProjectCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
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
            Self::Status { project, worktree } => Self::status(context, &project, worktree).await,
            Self::Operation(operation) => operation.run(context).await,
        }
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
}

/// Register a directory as a project.
#[derive(Debug, Args)]
pub struct AddArgs {
    /// The directory; a relative path is resolved here when the server
    /// shares this machine, and `~` on the server.
    path: String,
    /// Display name; defaults to the directory's name.
    #[arg(long)]
    name: Option<String>,
}

impl Leaf for CreateProject {
    type Args = AddArgs;

    fn params(args: &AddArgs, context: &Context) -> impl Future<Output = Result<Self>> {
        let local = Path::new(&args.path);
        let path = if context.same_host && local.is_relative() && !args.path.starts_with('~') {
            std::fs::canonicalize(local)
                .map(|absolute| absolute.display().to_string())
                .map_err(|source| Error::Check {
                    path: local.to_owned(),
                    source,
                })
        } else {
            Ok(args.path.clone())
        };
        ready(path.map(|path| Self {
            path,
            name: args.name.clone(),
        }))
    }

    fn present(_: AddArgs, _: Self, response: ProjectResult, context: &Context) -> Result<Exit> {
        let project = response.project;
        context.print(&project, |out| {
            writeln!(out, "{}  {}", project.name, project.path)
        })
    }
}

impl Leaf for ListProjects {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(*args))
    }

    fn present(_: Self, _: Self, response: ProjectList, context: &Context) -> Result<Exit> {
        let projects = response.projects;
        context.print(&projects, |out| {
            for project in &projects {
                writeln!(out, "{:<20} {}", project.name, project.path)?;
            }
            Ok(())
        })
    }
}

/// List the branches a new worktree can start from.
#[derive(Debug, Args)]
pub struct BranchesArgs {
    project: ProjectRef,
    /// Only branches whose names contain this.
    #[arg(long)]
    query: Option<String>,
    /// At most this many.
    #[arg(short = 'n', long, default_value_t = 50)]
    limit: u16,
}

impl Leaf for ListBranches {
    type Args = BranchesArgs;

    async fn params(args: &BranchesArgs, context: &Context) -> Result<Self> {
        Ok(Self {
            project: args.project.path(&context.client).await?,
            query: args.query.clone(),
            offset: None,
            limit: Some(args.limit),
        })
    }

    fn present(_: BranchesArgs, _: Self, response: BranchList, context: &Context) -> Result<Exit> {
        context.print(&response, |out| {
            for branch in &response.branches {
                let default = if response.default.as_ref() == Some(&branch.name) {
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
}

/// List the worktrees of a project's repository and the threads in each.
#[derive(Debug, Args)]
pub struct WorktreesArgs {
    project: ProjectRef,
}

impl Leaf for ListWorktrees {
    type Args = WorktreesArgs;

    async fn params(args: &WorktreesArgs, context: &Context) -> Result<Self> {
        Ok(Self {
            project: args.project.path(&context.client).await?,
        })
    }

    fn present(
        _: WorktreesArgs,
        _: Self,
        response: WorktreeList,
        context: &Context,
    ) -> Result<Exit> {
        let worktrees = response.worktrees;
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
}

impl Leaf for RemoveWorktree {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, Self { path, .. }: Self, _: Empty, context: &Context) -> Result<Exit> {
        context.print(&path, |out| writeln!(out, "removed {path}"))
    }
}

/// Show the staged and unstaged changes of a project's checkout, or of
/// another of its worktrees.
#[derive(Debug, Args)]
pub struct DiffArgs {
    project: ProjectRef,
    /// This worktree's root directory instead of the project's checkout.
    #[arg(long)]
    worktree: Option<String>,
}

impl Leaf for ReadGitDiff {
    type Args = DiffArgs;

    async fn params(args: &DiffArgs, context: &Context) -> Result<Self> {
        Ok(Self {
            checkout: GitCheckout::Project {
                project: args.project.path(&context.client).await?,
                worktree: args.worktree.clone(),
            },
        })
    }

    fn present(_: DiffArgs, _: Self, response: GitDiff, context: &Context) -> Result<Exit> {
        context.print(&response, |out| response.write_text(out))
    }
}

/// Search a project's files by path.
#[derive(Debug, Args)]
pub struct FilesArgs {
    project: ProjectRef,
    /// A fuzzy path query; empty lists the first files.
    #[arg(default_value = "")]
    query: String,
    /// At most this many, from 1 to 200.
    #[arg(short = 'n', long, default_value_t = 50)]
    limit: u16,
}

impl Leaf for SearchFiles {
    type Args = FilesArgs;

    async fn params(args: &FilesArgs, context: &Context) -> Result<Self> {
        Ok(Self {
            root: FileRoot::Project {
                project: args.project.path(&context.client).await?,
            },
            query: args.query.clone(),
            limit: Some(args.limit),
        })
    }

    fn present(_: FilesArgs, _: Self, response: FileList, context: &Context) -> Result<Exit> {
        let files = response.files;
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
                let path = file.paths.path();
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
        let (old, new) = match &self.file.paths {
            viz_protocol::GitChangePaths::Added(path) => ("/dev/null", path.as_str()),
            viz_protocol::GitChangePaths::Deleted(path) => (path.as_str(), "/dev/null"),
            viz_protocol::GitChangePaths::Same(_) | viz_protocol::GitChangePaths::Moved { .. } => {
                self.file.paths.display_paths()
            }
        };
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
