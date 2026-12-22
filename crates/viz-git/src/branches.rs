//! Branches and linked worktrees.

use std::path::{Path, PathBuf};

use crate::{Error, Repository, bytes_path, command, output, run, trim_newline};

/// A local or remote-tracking branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// Short branch name, without `refs/heads/` or `refs/remotes/`.
    pub name: String,
    /// Whether this is a remote-tracking branch.
    pub remote: bool,
    /// Whether this is the branch checked out in this checkout.
    pub current: bool,
}

/// A registered worktree of the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    /// Absolute worktree root.
    pub path: PathBuf,
    /// Checked-out branch, if attached.
    pub branch: Option<String>,
    /// Whether this is the main checkout or bare repository.
    pub main: bool,
    /// Whether this entry is the bare repository.
    pub bare: bool,
}

impl Repository {
    /// Local and remote-tracking branches, local branches first.
    ///
    /// # Errors
    /// Returns an error when Git cannot list references.
    pub async fn branches(&self) -> Result<Vec<Branch>, Error> {
        let mut git = command(self.open_path());
        git.args([
            "-c",
            "core.quotePath=false",
            "for-each-ref",
            "--format=%(refname)%00%(symref)%00%(HEAD)",
            "refs/heads",
            "refs/remotes",
        ]);
        let output = run(git).await?;
        Branch::parse_all(&output)
    }

    /// The main checkout first, then each linked worktree.
    ///
    /// # Errors
    /// Returns an error when Git cannot list worktrees.
    pub async fn worktrees(&self) -> Result<Vec<Worktree>, Error> {
        let mut git = command(self.open_path());
        git.args(["worktree", "list", "--porcelain", "-z"]);
        let output = run(git).await?;
        Ok(Worktree::parse_all(&output))
    }

    /// Creates a branch at `base` and checks it out at `path`.
    ///
    /// # Errors
    /// Returns an error when `path` is not absolute, the branch or base is
    /// invalid, or Git cannot add the worktree.
    pub async fn create_worktree(
        &self,
        path: &Path,
        branch: &str,
        base: &str,
    ) -> Result<(), Error> {
        if !path.is_absolute() {
            return Err(Error::Invalid("absolute worktree path"));
        }
        let mut git = command(self.open_path());
        git.args(["worktree", "add", "-b", branch, "--"])
            .arg(path)
            .arg(base);
        run(git).await?;
        Ok(())
    }

    /// Adds a linked worktree at `path` for `branch`.
    ///
    /// An existing local branch is checked out when no worktree already has
    /// it checked out; otherwise the branch is created from `HEAD`.
    ///
    /// # Errors
    /// Returns an error when `path` is not absolute or already exists, the
    /// branch is invalid or checked out elsewhere, or Git cannot add the
    /// worktree.
    pub async fn add_worktree(&self, path: &Path, branch: &str) -> Result<(), Error> {
        if !path.is_absolute() {
            return Err(Error::Invalid("absolute worktree path"));
        }
        if branch.is_empty() || branch == "HEAD" || branch == "@{-1}" || branch.starts_with('-') {
            return Err(Error::Invalid("branch name"));
        }
        let mut validate = command(self.open_path());
        validate
            .arg("check-ref-format")
            .arg(format!("refs/heads/{branch}"));
        if run(validate).await.is_err() {
            return Err(Error::Invalid("branch name"));
        }
        match tokio::fs::symlink_metadata(path).await {
            Ok(_) => return Err(Error::WorktreeExists),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut lookup = command(self.open_path());
        lookup.args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ]);
        let exists = output(&mut lookup).await?.status.success();
        let mut git = command(self.open_path());
        if exists {
            if self
                .worktrees()
                .await?
                .iter()
                .any(|worktree| worktree.branch.as_deref() == Some(branch))
            {
                return Err(Error::BranchCheckedOut(branch.to_owned()));
            }
            git.args(["worktree", "add", "--"]).arg(path).arg(branch);
        } else {
            git.args(["worktree", "add", "-b", branch, "--"])
                .arg(path)
                .arg("HEAD");
        }
        run(git).await?;
        Ok(())
    }

    /// Removes a clean linked worktree without deleting its branch.
    ///
    /// Untracked files always block removal, even when the user's Git config
    /// hides them from `status`.
    ///
    /// # Errors
    /// Returns an error when the worktree has local changes or Git cannot
    /// remove it.
    pub async fn remove_worktree(&self, path: &Path) -> Result<(), Error> {
        let mut git = command(self.open_path());
        git.args([
            "-c",
            "status.showUntrackedFiles=all",
            "worktree",
            "remove",
            "--",
        ])
        .arg(path);
        run(git).await?;
        Ok(())
    }
}

impl Branch {
    fn parse_all(output: &[u8]) -> Result<Vec<Self>, Error> {
        let mut branches = Vec::new();
        for line in output.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let fields = trim_newline(line)
                .split(|byte| *byte == 0)
                .collect::<Vec<_>>();
            let [name, symref, head] = fields.as_slice() else {
                return Err(Error::Invalid("git for-each-ref output"));
            };
            if !symref.is_empty() {
                continue;
            }
            let (remote, name) = if let Some(name) = name.strip_prefix(b"refs/remotes/") {
                (true, name)
            } else if let Some(name) = name.strip_prefix(b"refs/heads/") {
                (false, name)
            } else {
                continue;
            };
            branches.push(Self {
                name: String::from_utf8_lossy(name).into_owned(),
                remote,
                current: *head == b"*",
            });
        }
        branches.sort_by(|left, right| (left.remote, &left.name).cmp(&(right.remote, &right.name)));
        Ok(branches)
    }
}

impl Worktree {
    fn parse_all(output: &[u8]) -> Vec<Self> {
        let mut entries = Vec::new();
        let mut current: Option<Self> = None;
        for field in output.split(|byte| *byte == 0) {
            if let Some(path) = field.strip_prefix(b"worktree ") {
                if let Some(entry) = current.take() {
                    entries.push(entry);
                }
                current = Some(Self {
                    path: bytes_path(path),
                    branch: None,
                    main: entries.is_empty(),
                    bare: false,
                });
            } else if let Some(entry) = &mut current {
                if field == b"bare" {
                    entry.bare = true;
                } else if let Some(branch) = field.strip_prefix(b"branch refs/heads/") {
                    entry.branch = Some(String::from_utf8_lossy(branch).into_owned());
                }
            }
        }
        if let Some(entry) = current {
            entries.push(entry);
        }
        entries
    }
}
