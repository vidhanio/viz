//! Branches and linked worktrees.

use std::path::{Path, PathBuf};

use crate::{Error, Repository, bytes_path, command, run, trim_newline};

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

    /// Removes a clean linked worktree without deleting its branch.
    ///
    /// # Errors
    /// Returns an error when the worktree has local changes or Git cannot
    /// remove it.
    pub async fn remove_worktree(&self, path: &Path) -> Result<(), Error> {
        let mut git = command(self.open_path());
        git.args(["worktree", "remove", "--"]).arg(path);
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
