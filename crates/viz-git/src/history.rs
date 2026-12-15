//! A repository's own history: creating one, committing its whole checkout,
//! reading its log and reverting a commit. For repositories viz keeps, such
//! as a bot's files, where every change is a commit.

use std::path::{Path, PathBuf};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{Error, Repository, command, failure, output, run, trim_newline};

/// How a revert treats an interrupted revert already in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevertMode {
    /// Refuse any interrupted revert, even one matching the same target.
    Fresh,
    /// Recover only the interrupted revert owned by this run and target.
    RecoverInterrupted,
}

/// A dream integration's recorded outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DreamOutcome {
    Integrated,
    Conflicted,
}

/// How merging a branch into the checkout ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// The branch is in the checkout's history, by this merge or before it.
    Merged,
    /// Both sides changed the same lines of these files. The checkout is as
    /// it was before the merge.
    Conflicted { paths: Vec<String> },
}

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
        self.last(cancel)
            .await
            .map(Some)
            .map_err(|error| Error::PostCommit(Box::new(error)))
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

    /// Commits the inverse of `revision` as `author` with `message`, and
    /// returns that commit. Fails without changing anything when the
    /// checkout has changes the revert would touch or the revert conflicts.
    ///
    /// # Errors
    /// Returns an error when `revision` names no commit or Git cannot
    /// revert it cleanly.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "a revert names its revision, message, author, run owner, recovery mode, and cancellation"
    )]
    pub async fn revert(
        &self,
        revision: &str,
        message: &str,
        author: Signature<'_>,
        run_id: &str,
        mode: RevertMode,
        cancel: &CancellationToken,
    ) -> Result<Commit, Error> {
        let target = self
            .resolve(revision, cancel)
            .await
            .map_err(|_unknown| Error::Invalid("revision"))?;
        let checkout = self.checkout_path()?;
        let marker_path = self.identity.git_dir.join("VIZ_REVERT_RUN");
        let recovery_error = |error: Error| match (mode, error) {
            (
                RevertMode::RecoverInterrupted,
                error @ (Error::UncommittedChanges | Error::Cancelled),
            )
            | (RevertMode::Fresh, error) => error,
            (RevertMode::RecoverInterrupted, error) => Error::RevertAbort(Box::new(error)),
        };
        let revert_head = interrupted_revert(checkout, cancel)
            .await
            .map_err(recovery_error)?;
        let revert_in_progress = tokio::fs::try_exists(self.identity.git_dir.join("REVERT_HEAD"))
            .await
            .map_err(|io| recovery_error(Error::Io(io)))?;
        let mut stale_marker = false;
        match mode {
            RevertMode::Fresh => {
                if revert_in_progress || revert_head.is_some() {
                    return Err(Error::UncommittedChanges);
                }
                stale_marker = true;
            }
            RevertMode::RecoverInterrupted => {
                let marker = read_revert_marker(&marker_path)
                    .await
                    .map_err(recovery_error)?;
                match (&marker, revert_head.as_deref()) {
                    (Some((owner, owned_target)), Some(head))
                        if owner == run_id && owned_target == &target && head == target =>
                    {
                        verify_owned_recovery(checkout, &target, cancel)
                            .await
                            .map_err(recovery_error)?;
                        abort_revert(checkout)
                            .await
                            .map_err(|error| Error::RevertAbort(Box::new(error)))?;
                        remove_revert_marker(&marker_path)
                            .await
                            .map_err(recovery_error)?;
                    }
                    (Some((owner, owned_target)), None)
                        if owner == run_id && owned_target == &target && !revert_in_progress =>
                    {
                        stale_marker = true;
                    }
                    (None, None) if !revert_in_progress => {}
                    _ => return Err(Error::UncommittedChanges),
                }
            }
        }
        let mut status = command(checkout);
        status.args(["status", "--porcelain", "--untracked-files=no"]);
        let changes = output(&mut status, cancel).await?;
        if !changes.status.success() {
            return Err(failure(&status, &changes.stderr));
        }
        if !changes.stdout.is_empty() {
            return Err(Error::UncommittedChanges);
        }
        if stale_marker {
            remove_revert_marker(&marker_path).await?;
        }
        write_revert_marker(&marker_path, run_id, &target).await?;
        let mut git = command(checkout);
        git.args(["revert", "--no-commit", "--end-of-options", &target]);
        if let Err(error) = run(git, cancel).await {
            match interrupted_revert(checkout, cancel).await {
                Ok(Some(head)) if head == target => {
                    abort_revert(checkout)
                        .await
                        .map_err(|abort| Error::RevertAbort(Box::new(abort)))?;
                    remove_revert_marker(&marker_path).await?;
                }
                Ok(Some(_)) => {
                    return Err(Error::RevertAbort(Box::new(Error::UncommittedChanges)));
                }
                Ok(None) => {
                    if tokio::fs::try_exists(self.identity.git_dir.join("REVERT_HEAD"))
                        .await
                        .map_err(|io| Error::RevertAbort(Box::new(Error::Io(io))))?
                    {
                        return Err(Error::RevertAbort(Box::new(Error::UncommittedChanges)));
                    }
                    remove_revert_marker(&marker_path).await?;
                }
                Err(inspect) => {
                    return Err(Error::RevertAbort(Box::new(inspect)));
                }
            }
            return Err(error);
        }
        let mut git = signed(checkout, author);
        git.args(["commit", "--quiet", "--no-verify", "-m", message]);
        if let Err(error) = run(git, cancel).await {
            abort_revert(checkout)
                .await
                .map_err(|abort| Error::RevertAbort(Box::new(abort)))?;
            remove_revert_marker(&marker_path).await?;
            return Err(error);
        }
        if let Err(error) = remove_revert_marker(&marker_path).await {
            tracing::warn!(%error, "removing revert ownership marker");
        }
        self.last(cancel)
            .await
            .map_err(|error| Error::PostCommit(Box::new(error)))
    }

    /// Removes the interrupted-revert ownership marker when `run` owns it.
    ///
    /// # Errors
    /// Returns an error when the marker cannot be read or removed.
    pub async fn clear_revert_marker(&self, run: &str) -> Result<(), Error> {
        let path = self.identity.git_dir.join("VIZ_REVERT_RUN");
        if let Some((owner, _)) = read_revert_marker(&path).await?
            && owner == run
        {
            remove_revert_marker(&path).await?;
        }
        Ok(())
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

    /// The commit `revision` names.
    ///
    /// # Errors
    /// Returns an error when it names none or Git fails.
    pub async fn commit(
        &self,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<Commit, Error> {
        let revision = self.resolve(revision, cancel).await?;
        let mut git = command(self.open_path());
        git.args([
            "log",
            "-1",
            "-z",
            "--format=%H%x00%ct%x00%s",
            "--end-of-options",
        ])
        .arg(revision);
        Commit::parse_all(&run(git, cancel).await?)?
            .pop()
            .ok_or(Error::Invalid("revision"))
    }

    /// The commit whose message carries `Viz-Run: <run>`, if Git history has
    /// one: the evidence a repository run already applied.
    ///
    /// # Errors
    /// Returns an error when Git fails.
    pub async fn find_run_commit(
        &self,
        run: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, Error> {
        let trailer = format!("Viz-Run: {run}");
        let mut git = command(self.open_path());
        git.args(["log", "HEAD", "--fixed-strings", "--format=%H%x00%B%x1e"])
            .arg(format!("--grep={trailer}"));
        let output = output(&mut git, cancel).await?;
        if !output.status.success() {
            return Err(failure(&git, &output.stderr));
        }
        for record in String::from_utf8_lossy(&output.stdout).split('\u{1e}') {
            let Some((revision, message)) = record.split_once('\0') else {
                continue;
            };
            if message.lines().any(|line| line.trim() == trailer) {
                return Ok(Some(revision.trim().to_owned()));
            }
        }
        Ok(None)
    }

    /// The exact dream integration outcome trailer on `revision`, if it has
    /// one.
    ///
    /// # Errors
    /// Returns an error when Git fails or the trailer is malformed.
    pub async fn dream_outcome(
        &self,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<DreamOutcome>, Error> {
        let mut git = command(self.open_path());
        git.args(["show", "-s", "--format=%B", "--end-of-options", revision]);
        let output = output(&mut git, cancel).await?;
        if !output.status.success() {
            return Err(failure(&git, &output.stderr));
        }
        let mut outcome = None;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(value) = line.trim().strip_prefix("Viz-Dream-Outcome: ") else {
                continue;
            };
            let parsed = match value {
                "integrated" => DreamOutcome::Integrated,
                "conflicted" => DreamOutcome::Conflicted,
                _ => return Err(Error::Invalid("dream outcome trailer")),
            };
            if outcome.replace(parsed).is_some() {
                return Err(Error::Invalid("duplicate dream outcome trailer"));
            }
        }
        Ok(outcome)
    }

    /// Whether `branch` is already an ancestor of `HEAD`.
    ///
    /// # Errors
    /// Returns an error when `branch` names no commit or Git fails.
    pub async fn is_merged(&self, branch: &str, cancel: &CancellationToken) -> Result<bool, Error> {
        let mut git = command(self.open_path());
        git.args([
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            branch,
            "HEAD",
        ]);
        match output(&mut git, cancel).await?.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Error::Invalid("branch")),
        }
    }

    /// Merges `branch` into the checked-out branch with a merge commit by
    /// `author`, or reports the files it conflicts on and leaves the
    /// checkout as it was. A branch already in its history is merged.
    ///
    /// # Errors
    /// Returns an error when `branch` names no commit or Git fails.
    pub async fn merge(
        &self,
        branch: &str,
        message: &str,
        author: Signature<'_>,
        cancel: &CancellationToken,
    ) -> Result<Merge, Error> {
        let checkout = self.checkout_path()?;
        let mut git = command(checkout);
        git.args([
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            branch,
            "HEAD",
        ]);
        match output(&mut git, cancel).await?.status.code() {
            Some(0) => return Ok(Merge::Merged),
            Some(1) => {}
            _ => return Err(Error::Invalid("branch")),
        }
        let mut git = signed(checkout, author);
        git.args([
            "merge",
            "--no-ff",
            "--no-verify",
            "-m",
            message,
            "--end-of-options",
            branch,
        ]);
        if output(&mut git, cancel).await?.status.success() {
            return Ok(Merge::Merged);
        }
        let mut git = command(checkout);
        git.args(["diff", "--name-only", "-z", "--diff-filter=U"]);
        let paths = run(git, cancel)
            .await?
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect();
        let mut abort = command(checkout);
        abort.args(["merge", "--abort"]);
        run(abort, &CancellationToken::new()).await?;
        Ok(Merge::Conflicted { paths })
    }

    /// The commit `revision` names.
    ///
    /// # Errors
    /// Returns an error when it names none or Git fails.
    pub async fn resolve(
        &self,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<String, Error> {
        let mut git = command(self.open_path());
        git.args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
            .arg(format!("{revision}^{{commit}}"));
        let output = run(git, cancel)
            .await
            .map_err(|_unknown| Error::Invalid("revision"))?;
        Ok(String::from_utf8_lossy(trim_newline(&output)).into_owned())
    }

    async fn last(&self, cancel: &CancellationToken) -> Result<Commit, Error> {
        self.log(1, cancel)
            .await?
            .pop()
            .ok_or(Error::Invalid("a commit at HEAD"))
    }
}

/// The run and target recorded by an interrupted revert's ownership marker.
async fn read_revert_marker(path: &Path) -> Result<Option<(String, String)>, Error> {
    match tokio::fs::read_to_string(path).await {
        Ok(contents) => {
            let mut lines = contents.lines();
            let run = lines.next().unwrap_or_default().to_owned();
            let target = lines.next().unwrap_or_default().to_owned();
            if run.is_empty() || target.is_empty() || lines.next().is_some() {
                return Err(Error::Invalid("revert marker"));
            }
            Ok(Some((run, target)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Writes an interrupted revert's ownership marker atomically.
async fn write_revert_marker(path: &Path, run: &str, target: &str) -> Result<(), Error> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    tokio::fs::write(&temporary, format!("{run}\n{target}\n")).await?;
    if let Err(error) = tokio::fs::rename(&temporary, path).await {
        drop(tokio::fs::remove_file(&temporary).await);
        return Err(error.into());
    }
    Ok(())
}

/// Removes an interrupted revert's ownership marker, if present.
async fn remove_revert_marker(path: &Path) -> Result<(), Error> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The tree-ish `target` is reverted back to: `target^` for a normal commit, or
/// the empty tree OID for a root commit.
async fn revert_parent(
    checkout: &Path,
    target: &str,
    cancel: &CancellationToken,
) -> Result<String, Error> {
    let mut lineage = command(checkout);
    lineage
        .args(["rev-list", "--parents", "-n", "1", "--end-of-options"])
        .arg(target);
    let result = output(&mut lineage, cancel).await?;
    if !result.status.success() {
        return Err(failure(&lineage, &result.stderr));
    }
    let lineage = String::from_utf8_lossy(trim_newline(&result.stdout));
    if lineage.split_whitespace().nth(1).is_some() {
        return Ok(format!("{target}^"));
    }
    let mut empty = command(checkout);
    empty.args(["hash-object", "-t", "tree", "/dev/null"]);
    let result = output(&mut empty, cancel).await?;
    if !result.status.success() {
        return Err(failure(&empty, &result.stderr));
    }
    Ok(String::from_utf8_lossy(trim_newline(&result.stdout)).into_owned())
}

/// Proves the index holds only the staged revert of `target` onto `HEAD`,
/// with no unstaged tracked changes, before recovery aborts it.
async fn verify_owned_recovery(
    checkout: &Path,
    target: &str,
    cancel: &CancellationToken,
) -> Result<(), Error> {
    let mut unstaged = command(checkout);
    unstaged.args(["diff", "--quiet"]);
    let diff = output(&mut unstaged, cancel).await?;
    match diff.status.code() {
        Some(0) => {}
        Some(1) => return Err(Error::UncommittedChanges),
        _ => return Err(failure(&unstaged, &diff.stderr)),
    }
    let mut unmerged = command(checkout);
    unmerged.args(["ls-files", "--unmerged"]);
    let conflicts = output(&mut unmerged, cancel).await?;
    if !conflicts.status.success() {
        return Err(failure(&unmerged, &conflicts.stderr));
    }
    if !conflicts.stdout.is_empty() {
        return Err(Error::UncommittedChanges);
    }
    let mut staged = command(checkout);
    staged.args(["write-tree"]);
    let tree = output(&mut staged, cancel).await?;
    if !tree.status.success() {
        return Err(failure(&staged, &tree.stderr));
    }
    let index = String::from_utf8_lossy(trim_newline(&tree.stdout))
        .trim()
        .to_owned();
    let parent = revert_parent(checkout, target, cancel).await?;
    let mut merge = command(checkout);
    merge
        .args(["merge-tree", "--write-tree"])
        .arg(format!("--merge-base={target}"))
        .arg("HEAD")
        .arg(&parent);
    let merged = output(&mut merge, cancel).await?;
    match merged.status.code() {
        Some(0) => {}
        Some(1) => return Err(Error::UncommittedChanges),
        _ => return Err(failure(&merge, &merged.stderr)),
    }
    let expected = String::from_utf8_lossy(trim_newline(&merged.stdout))
        .trim()
        .to_owned();
    if index != expected {
        return Err(Error::UncommittedChanges);
    }
    Ok(())
}

/// The commit an interrupted `git revert --no-commit` targets, if any.
async fn interrupted_revert(
    checkout: &Path,
    cancel: &CancellationToken,
) -> Result<Option<String>, Error> {
    let mut git = command(checkout);
    git.args(["rev-parse", "--verify", "--quiet", "REVERT_HEAD^{commit}"]);
    let result = output(&mut git, cancel).await?;
    if result.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(trim_newline(&result.stdout)).into_owned(),
        ));
    }
    if result.status.code() == Some(1) && result.stderr.is_empty() {
        return Ok(None);
    }
    Err(failure(&git, &result.stderr))
}

/// Aborts a revert in progress, preserving whatever it had not yet changed.
async fn abort_revert(checkout: &Path) -> Result<(), Error> {
    let mut abort = command(checkout);
    abort.args(["revert", "--abort"]);
    run(abort, &CancellationToken::new()).await.map(|_| ())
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
