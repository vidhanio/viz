//! Running a repository's hooks where Git would.
//!
//! Hooks are the repository owner's own programs, so they are the one thing
//! viz executes rather than doing in process. Each runs directly, without a
//! shell, in its own process group so a timeout or cancellation also stops
//! anything it started.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

#[cfg(windows)]
use process_wrap::tokio::JobObject;
#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
use process_wrap::tokio::{CommandWrap, KillOnDrop};
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

use crate::Error;

/// How long a hook may run.
const HOOK_TIMEOUT: Duration = Duration::from_secs(120);
/// The most of a failing hook's error output kept for its message.
const DIAGNOSTIC_LIMIT: usize = 8 * 1024;

/// A hook to run, resolved while the repository is open.
#[derive(Debug)]
pub struct Hook {
    program: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
}

impl Hook {
    /// The `post-checkout` hook Git runs after `git worktree add`, if the
    /// repository has an executable one, for the new `worktree` at `commit`.
    pub fn post_checkout(
        worktree: &gix::Repository,
        commit: gix::ObjectId,
    ) -> Result<Option<Self>, Error> {
        let cwd = worktree.workdir().ok_or(Error::Bare)?.to_owned();
        let program = hooks_dir(worktree, &cwd).join("post-checkout");
        if !is_executable(&program) {
            return Ok(None);
        }
        Ok(Some(Self {
            program,
            args: vec![
                worktree.object_hash().null().to_string(),
                commit.to_string(),
                "1".to_owned(),
            ],
            cwd,
        }))
    }

    /// Runs the hook to completion.
    ///
    /// # Errors
    /// Fails if it can't start, exits unsuccessfully, takes too long, or is
    /// cancelled.
    pub async fn run(self, cancel: &CancellationToken) -> Result<(), Error> {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(&self.cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut wrapped = CommandWrap::from(command);
        wrapped.wrap(KillOnDrop);
        #[cfg(unix)]
        wrapped.wrap(ProcessGroup::leader());
        #[cfg(windows)]
        wrapped.wrap(JobObject);
        let mut child = wrapped.spawn()?;
        let stderr = child.stderr().take();
        let work = async {
            let mut diagnostic = Vec::new();
            if let Some(stderr) = stderr {
                let mut stderr = stderr.take(DIAGNOSTIC_LIMIT as u64);
                stderr.read_to_end(&mut diagnostic).await?;
                tokio::io::copy(&mut stderr.into_inner(), &mut tokio::io::sink()).await?;
            }
            let status = child.wait().await?;
            Ok::<_, Error>((status, diagnostic))
        };
        let (status, diagnostic) = tokio::select! {
            () = cancel.cancelled() => return Err(Error::Cancelled),
            result = tokio::time::timeout(HOOK_TIMEOUT, work) => {
                result.map_err(|_| Error::HookTimeout)??
            }
        };
        if status.success() {
            return Ok(());
        }
        Err(Error::Hook {
            status,
            message: printable(&diagnostic),
        })
    }
}

/// `core.hooksPath`, relative to the checkout like Git, or the shared `hooks`
/// directory.
fn hooks_dir(repo: &gix::Repository, cwd: &Path) -> PathBuf {
    let configured = repo
        .config_snapshot()
        .trusted_path("core.hooksPath")
        .ok()
        .flatten();
    configured.map_or_else(|| repo.common_dir().join("hooks"), |path| cwd.join(path))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// A hook's error output as one readable message: control characters and
/// terminal escapes dropped, trimmed.
fn printable(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' {
            // Skip a CSI sequence's parameters up to its final byte.
            if chars.next_if_eq(&'[').is_some() {
                while chars
                    .next()
                    .is_some_and(|next| !('@'..='~').contains(&next))
                {}
            }
            continue;
        }
        if character == '\n' || !character.is_control() {
            out.push(character);
        }
    }
    out.trim().to_owned()
}
