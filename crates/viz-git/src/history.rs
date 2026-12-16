//! Repository initialization, commits, and history.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    Error, Repository, command, failure, output, output_until, run, run_until, trim_newline,
};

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
    pub async fn init(path: &Path) -> Result<Self, Error> {
        let mut git = command(path);
        git.args(["init", "--quiet", "--initial-branch=main"]);
        run(git).await?;
        Self::open(path).await
    }

    /// Commits every change in the checkout, untracked files included, with
    /// `message`. Returns the new commit, or `None` when nothing changed.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn commit_all(&self, message: &str) -> Result<Option<Commit>, Error> {
        self.commit(message, None).await
    }

    /// Like [`Self::commit_all`], stopping Git gracefully when `cancel` fires.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] after terminating Git when cancelled, or
    /// another error from Git.
    pub async fn commit_all_cancellable(
        &self,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Commit>, Error> {
        self.commit(message, Some(cancel)).await
    }

    async fn commit(
        &self,
        message: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Option<Commit>, Error> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(Error::Cancelled);
        }
        let checkout = self.checkout_path()?;
        let mut git = command(checkout);
        git.args(["add", "--all"]);
        run_until(git, cancel).await?;
        let mut git = command(checkout);
        git.args(["diff", "--cached", "--quiet"]);
        let status = output_until(&mut git, cancel).await?;
        match status.status.code() {
            Some(0) => return Ok(None),
            Some(1) => {}
            _ => return Err(failure(&git, &status.stderr)),
        }
        let mut git = command(checkout);
        git.args([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--no-verify",
            "-m",
            message,
        ]);
        run_until(git, cancel).await?;
        self.last().await.map(Some)
    }

    /// `HEAD`'s commit, or `None` before the first commit.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn head(&self) -> Result<Option<String>, Error> {
        let mut git = command(self.open_path());
        git.args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
        let result = output(&mut git).await?;
        if result.status.success() {
            return Ok(Some(
                String::from_utf8_lossy(trim_newline(&result.stdout)).into_owned(),
            ));
        }
        if result.status.code() != Some(1) || !result.stderr.is_empty() {
            return Err(failure(&git, &result.stderr));
        }

        // `HEAD^{commit}` also exits 1 for an existing HEAD whose commit
        // object is missing; only an absent HEAD reference is an unborn repo.
        let mut verify = command(self.open_path());
        verify.args(["rev-parse", "--verify", "--quiet", "HEAD"]);
        let head = output(&mut verify).await?;
        if head.status.success() {
            return Err(failure(
                &git,
                b"HEAD exists but does not resolve to a commit",
            ));
        }
        if head.status.code() == Some(1) && head.stderr.is_empty() {
            return Ok(None);
        }
        Err(failure(&verify, &head.stderr))
    }

    /// The `limit` latest commits, newest first.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn log(&self, limit: usize) -> Result<Vec<Commit>, Error> {
        if self.head().await?.is_none() {
            return Ok(Vec::new());
        }
        let mut git = command(self.open_path());
        git.args(["log", "-z", "--format=%H%x00%ct%x00%s"])
            .arg(format!("--max-count={limit}"));
        Commit::parse_all(&run(git).await?)
    }

    async fn last(&self) -> Result<Commit, Error> {
        self.log(1)
            .await?
            .pop()
            .ok_or(Error::Invalid("commit at HEAD"))
    }
}
