//! Repository initialization and best-effort bot-home snapshot commits.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, command, failure, output_until, run, run_until};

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

    /// Commits every change in the checkout, untracked files included, as a
    /// best-effort snapshot with `message`, stopping Git gracefully when
    /// `cancel` fires. Returns whether a new commit was created.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] after terminating Git when cancelled, or
    /// another error from Git.
    pub async fn commit_all_cancellable(
        &self,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, Error> {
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
            Some(0) => return Ok(false),
            Some(1) => {}
            _ => return Err(failure(&git, &status.stderr)),
        }
        let mut git = command(checkout);
        let fallback_identity = self.missing_identity(checkout, cancel).await?;
        git.args(["-c", "commit.gpgsign=false"]);
        for (key, value) in fallback_identity {
            git.arg("-c").arg(format!("{key}={value}"));
        }
        git.args(["commit", "--quiet", "--no-verify", "-m", message]);
        run_until(git, Some(cancel)).await?;
        Ok(true)
    }

    async fn missing_identity(
        &self,
        checkout: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<(&'static str, &'static str)>, Error> {
        let mut missing = Vec::new();
        for (key, fallback) in [("user.name", "viz"), ("user.email", "viz@local")] {
            let mut git = command(checkout);
            git.args(["config", "--get", key]);
            let output = output_until(&mut git, Some(cancel)).await?;
            if !output.status.success() || output.stdout.trim_ascii().is_empty() {
                missing.push((key, fallback));
            }
        }
        Ok(missing)
    }
}
