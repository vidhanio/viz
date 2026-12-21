//! Repository initialization and bot-home commits.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, command, failure, output_until, run, run_until};

/// One commit, as creating it reports it.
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
    /// Reads one entry from `git log -1 -z --format=%H%x00%ct%x00%s`.
    fn parse(output: &[u8]) -> Result<Self, Error> {
        let mut fields = output.split(|byte| *byte == 0);
        let (Some(revision), Some(time), Some(summary)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(Error::Invalid("git log output"));
        };
        if revision.is_empty() {
            return Err(Error::Invalid("git log output"));
        }
        Ok(Self {
            revision: String::from_utf8_lossy(revision).trim().to_owned(),
            summary: String::from_utf8_lossy(summary).into_owned(),
            time: String::from_utf8_lossy(time)
                .parse()
                .map_err(|_unparsable| Error::Invalid("git commit time"))?,
        })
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
    /// `message`, stopping Git gracefully when `cancel` fires. Returns the new
    /// commit, or `None` when nothing changed.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] after terminating Git when cancelled, or
    /// another error from Git.
    pub async fn commit_all_cancellable(
        &self,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Commit>, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let checkout = self.checkout_path()?;
        let mut git = command(checkout);
        git.args(["add", "--all"]);
        run_until(git, Some(cancel)).await?;
        let mut git = command(checkout);
        git.args(["diff", "--cached", "--quiet"]);
        let status = output_until(&mut git, Some(cancel)).await?;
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
        run_until(git, Some(cancel)).await?;
        self.last().await.map(Some)
    }

    async fn last(&self) -> Result<Commit, Error> {
        let mut git = command(self.open_path());
        git.args(["log", "-1", "-z", "--format=%H%x00%ct%x00%s"]);
        Commit::parse(&run(git).await?)
    }
}
