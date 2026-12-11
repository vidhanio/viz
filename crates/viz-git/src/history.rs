//! A repository's own history: creating one, committing its whole checkout,
//! reading its log and reverting a commit. For repositories viz keeps, such
//! as a bot's files, where every change is a commit.

use std::path::Path;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, command, output, run, trim_newline};

/// Who a commit is by.
#[derive(Debug, Clone, Copy)]
pub struct Signature<'a> {
    pub name: &'a str,
    pub email: &'a str,
}

/// One commit, as a log lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The full object name.
    pub revision: String,
    /// The message's first line.
    pub summary: String,
    /// Commit time, in seconds since the Unix epoch.
    pub time: i64,
}

impl Commit {
    /// Reads `git log -z --format=%H%x00%ct%x00%s` output.
    fn parse_all(output: &[u8]) -> Result<Vec<Self>, Error> {
        let mut fields = output.split(|byte| *byte == 0);
        let mut commits = Vec::new();
        while let Some(revision) = fields.next().filter(|field| !field.is_empty()) {
            let (Some(time), Some(summary)) = (fields.next(), fields.next()) else {
                return Err(Error::Invalid("git log output"));
            };
            commits.push(Self {
                revision: String::from_utf8_lossy(revision).trim().to_owned(),
                summary: String::from_utf8_lossy(summary).into_owned(),
                time: String::from_utf8_lossy(time)
                    .parse()
                    .map_err(|_unparsable| Error::Invalid("git commit time"))?,
            });
        }
        Ok(commits)
    }
}

impl Repository {
    /// Creates an empty repository at `path`, on branch `main`.
    ///
    /// # Errors
    /// Returns an error when Git cannot create it.
    pub async fn init(path: &Path, cancel: &CancellationToken) -> Result<Self, Error> {
        let mut git = command(path);
        git.args(["init", "--quiet", "--initial-branch=main"]);
        run(git, cancel).await?;
        Self::discover(path, cancel).await
    }

    /// Commits every change in the checkout, untracked files included, as
    /// `author` with `message`. Returns the commit, or `None` when nothing
    /// changed.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn commit_all(
        &self,
        message: &str,
        author: Signature<'_>,
        cancel: &CancellationToken,
    ) -> Result<Option<Commit>, Error> {
        let checkout = self.checkout_path()?;
        let mut git = command(checkout);
        git.args(["add", "--all"]);
        run(git, cancel).await?;
        let mut git = command(checkout);
        git.args(["diff", "--cached", "--quiet"]);
        match output(&mut git, cancel).await?.status.code() {
            Some(0) => return Ok(None),
            Some(1) => {}
            _ => return Err(Error::Invalid("git diff exit status")),
        }
        let mut git = signed(checkout, author);
        git.args(["commit", "--quiet", "--no-verify", "-m", message]);
        run(git, cancel).await?;
        self.last(cancel).await.map(Some)
    }

    /// The `limit` latest commits, newest first.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn log(
        &self,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<Commit>, Error> {
        if self.head(cancel).await?.is_none() {
            return Ok(Vec::new());
        }
        let mut git = command(self.open_path());
        git.args(["log", "-z", "--format=%H%x00%ct%x00%s"])
            .arg(format!("--max-count={limit}"));
        Commit::parse_all(&run(git, cancel).await?)
    }

    /// Commits the inverse of `revision` as `author`, and returns that
    /// commit. Fails without changing anything when the checkout has
    /// changes the revert would touch or the revert conflicts.
    ///
    /// # Errors
    /// Returns an error when `revision` names no commit or Git cannot
    /// revert it cleanly.
    pub async fn revert(
        &self,
        revision: &str,
        author: Signature<'_>,
        cancel: &CancellationToken,
    ) -> Result<Commit, Error> {
        let checkout = self.checkout_path()?;
        let mut git = command(checkout);
        git.args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
            .arg(format!("{revision}^{{commit}}"));
        let target = run(git, cancel)
            .await
            .map_err(|_unknown| Error::Invalid("revision"))?;
        let target = String::from_utf8_lossy(trim_newline(&target)).into_owned();
        let mut git = signed(checkout, author);
        git.args(["revert", "--no-edit", "--end-of-options", &target]);
        if let Err(error) = run(git, cancel).await {
            let mut abort = command(checkout);
            abort.args(["revert", "--abort"]);
            drop(run(abort, &CancellationToken::new()).await);
            return Err(error);
        }
        self.last(cancel).await
    }

    /// The bytes of file `path` at commit `revision`, or `None` when it has
    /// no such file.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn read_at(
        &self,
        revision: &str,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<u8>>, Error> {
        let mut git = command(self.open_path());
        git.args(["cat-file", "blob", "--end-of-options"])
            .arg(format!("{revision}:{path}"));
        let output = output(&mut git, cancel).await?;
        Ok(output.status.success().then_some(output.stdout))
    }

    /// The names in directory `path` at commit `revision`, empty when it has
    /// no such directory.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn list_at(
        &self,
        revision: &str,
        path: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, Error> {
        let mut git = command(self.open_path());
        git.args(["ls-tree", "-z", "--name-only", "--end-of-options"])
            .arg(format!("{revision}:{path}"));
        let output = output(&mut git, cancel).await?;
        if !output.status.success() {
            return Ok(Vec::new());
        }
        Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect())
    }

    /// `HEAD`'s commit, or `None` before the first commit.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn head(&self, cancel: &CancellationToken) -> Result<Option<String>, Error> {
        let mut git = command(self.open_path());
        git.args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
        let output = output(&mut git, cancel).await?;
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(trim_newline(&output.stdout)).into_owned()))
    }

    async fn last(&self, cancel: &CancellationToken) -> Result<Commit, Error> {
        self.log(1, cancel)
            .await?
            .pop()
            .ok_or(Error::Invalid("a commit at HEAD"))
    }
}

/// `git` in `dir`, committing as `author` without the user's signing setup,
/// which may prompt or need a key the server cannot reach.
fn signed(dir: &Path, author: Signature<'_>) -> Command {
    let mut git = command(dir);
    git.args(["-c", "commit.gpgsign=false"])
        .env("GIT_AUTHOR_NAME", author.name)
        .env("GIT_AUTHOR_EMAIL", author.email)
        .env("GIT_COMMITTER_NAME", author.name)
        .env("GIT_COMMITTER_EMAIL", author.email);
    git
}
