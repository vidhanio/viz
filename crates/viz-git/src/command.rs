//! Run Git asynchronously in an isolated process group and retain bounded,
//! sanitized diagnostics.

use std::{
    ffi::OsStr,
    io,
    path::Path,
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::LazyLock,
    time::Duration,
};

#[cfg(windows)]
use process_wrap::tokio::JobObject;
#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use regex::Regex;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, BufReader},
    process::Command,
};
use tokio_util::sync::CancellationToken;

use crate::Error;

const DIAGNOSTIC_LIMIT: usize = 8 * 1024;
const STDOUT_LIMIT: usize = 32 * 1024 * 1024;
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Failure classes a caller can use to present a recovery action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandFailure {
    Authentication,
    HostKey,
    Other,
}

pub fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GIT_TRACE", "0")
        .env("GIT_TRACE_PACKET", "0")
        .env("GIT_TRACE_CURL", "0")
        .env("GIT_CURL_VERBOSE", "0")
        .env("GIT_TRACE2", "0")
        .env("GIT_TRACE2_EVENT", "0")
        .env("GIT_TRACE2_PERF", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_NAMESPACE")
        .arg("--literal-pathspecs")
        .stdin(Stdio::null());
    command
}

/// Wraps a `tokio::process::Command` in its own process group (Unix) or job
/// object (Windows) with kill-on-drop so timeouts and cancellations terminate
/// Git hooks and SSH helpers as well as Git itself.
pub fn wrap(command: Command) -> CommandWrap {
    let mut wrapped = CommandWrap::from(command);
    wrapped.wrap(KillOnDrop);
    #[cfg(unix)]
    wrapped.wrap(ProcessGroup::leader());
    #[cfg(windows)]
    wrapped.wrap(JobObject);
    wrapped
}

pub async fn kill_group(child: &mut Box<dyn ChildWrapper>) {
    let _ = Pin::from(child.kill()).await;
}

pub async fn run(
    cwd: &Path,
    operation: &'static str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Error> {
    let mut command = git(cwd);
    command.arg(operation).args(args);
    output(command, operation, cancel).await
}

pub async fn run_read(
    cwd: &Path,
    operation: &'static str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Error> {
    let mut command = git(cwd);
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg(operation)
        .args(args);
    output(command, operation, cancel).await
}

pub async fn output(
    mut command: Command,
    operation: &'static str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = wrap(command).spawn()?;
    let stdout = child
        .stdout()
        .take()
        .ok_or(Error::Invalid("git stdout pipe"))?;
    let stderr = child
        .stderr()
        .take()
        .ok_or(Error::Invalid("git stderr pipe"))?;

    let work = async {
        let wait = async { child.wait().await.map_err(Error::Io) };
        let stdout = bounded_stdout(stdout);
        let stderr = async { bounded_diagnostic(stderr).await.map_err(Error::Io) };
        tokio::try_join!(wait, stdout, stderr)
    };
    let result = tokio::select! {
        () = cancel.cancelled() => Err(Error::Cancelled),
        result = tokio::time::timeout(COMMAND_TIMEOUT, work) => {
            result.unwrap_or(Err(Error::Invalid("git command timed out")))
        }
    };
    let (status, stdout, stderr) = match result {
        Ok(parts) => parts,
        Err(error) => {
            kill_group(&mut child).await;
            return Err(error);
        }
    };

    if status.success() {
        return Ok(stdout);
    }
    let stdout = diagnostic_prefix(&stdout);
    let message = if stderr.trim().is_empty() {
        &stdout
    } else {
        &stderr
    };
    Err(command_error(
        operation,
        status,
        &format!("{stderr}\n{stdout}"),
        message,
    ))
}

async fn bounded_stdout(pipe: impl AsyncRead + Unpin) -> Result<Vec<u8>, Error> {
    let mut kept = Vec::new();
    pipe.take(STDOUT_LIMIT as u64 + 1)
        .read_to_end(&mut kept)
        .await?;
    if kept.len() > STDOUT_LIMIT {
        return Err(Error::Invalid("git stdout exceeded size limit"));
    }
    Ok(kept)
}

pub fn clone_failure(status: ExitStatus, message: &str) -> Error {
    command_error("clone", status, message, message)
}

fn command_error(
    operation: &'static str,
    status: ExitStatus,
    diagnostic: &str,
    message: &str,
) -> Error {
    let kind = classify(diagnostic);
    let message = sanitize(message);
    Error::Command {
        operation,
        status,
        kind,
        message,
    }
}

/// Drains the pipe so Git never blocks on it, keeping the first whole lines
/// that fit.
async fn bounded_diagnostic(pipe: impl AsyncRead + Unpin) -> io::Result<String> {
    let mut pipe = BufReader::new(pipe);
    let mut kept = Vec::new();
    (&mut pipe)
        .take(DIAGNOSTIC_LIMIT as u64 + 1)
        .read_to_end(&mut kept)
        .await?;
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    Ok(diagnostic_prefix(&kept))
}

fn diagnostic_prefix(bytes: &[u8]) -> String {
    let bytes = if bytes.len() > DIAGNOSTIC_LIMIT {
        let prefix = &bytes[..DIAGNOSTIC_LIMIT];
        &prefix[..prefix.iter().rposition(|byte| *byte == b'\n').unwrap_or(0)]
    } else {
        bytes
    };
    String::from_utf8_lossy(bytes).into_owned()
}

fn classify(message: &str) -> CommandFailure {
    let message = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| message.contains(needle));
    if has(&[
        "host key verification failed",
        "remote host identification has changed",
        "no host key is known",
    ]) {
        CommandFailure::HostKey
    } else if has(&[
        "authentication failed",
        "permission denied (",
        "terminal prompts disabled",
        "invalid username or token",
        "access denied",
        "returned error: 401",
        "returned error: 403",
    ]) {
        CommandFailure::Authentication
    } else {
        CommandFailure::Other
    }
}

fn sanitize(message: &str) -> String {
    static ESCAPES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b(?:\][^\x07\x1b]*(?:\x07|\x1b\\|$)|\[[0-?]*[ -/]*[@-~])")
            .expect("escape sequence regex is valid")
    });
    static URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)[a-z][a-z0-9+.-]*://[^\s<>"'\\]+"#).expect("URL regex is valid")
    });
    let plain: String = ESCAPES
        .replace_all(message, "")
        .chars()
        .filter(|character| *character == '\n' || !character.is_control())
        .collect();
    let redacted = URL.replace_all(&plain, |captures: &regex::Captures<'_>| {
        let url = &captures[0];
        let (scheme, rest) = url.split_once("://").unwrap_or_default();
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let path = path.split(['?', '#']).next().unwrap_or_default();
        format!("{scheme}://{host}{path}")
    });
    redacted
        .trim()
        .chars()
        .scan(0, |bytes, character| {
            *bytes += character.len_utf8();
            (*bytes <= DIAGNOSTIC_LIMIT).then_some(character)
        })
        .collect()
}
