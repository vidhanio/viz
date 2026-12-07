//! OpenSSH stdio streams and bounded handshake diagnostics.

use std::{
    io,
    pin::Pin,
    process::Stdio,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};

use crate::{Error, Result};

/// The last part of SSH's standard error kept for handshake diagnostics.
const STDERR_LIMIT: usize = 8192;

/// One SSH child's standard output and optional standard input.
///
/// Keeping the process handle alive here means dropping the stream also drops
/// the SSH child (`kill_on_drop`), while [`SshProcess`] clones can still
/// explain a failed handshake. Shutdown drops the input handle so the child
/// sees EOF while the process handle remains owned.
pub struct SshStream {
    stdout: ChildStdout,
    stdin: Option<ChildStdin>,
    _process: SshProcess,
}

/// Where a killed child's exit status and stderr tail are returned.
type FailureReply = oneshot::Sender<(Option<std::process::ExitStatus>, Vec<u8>)>;

/// A cloneable handle to the task that owns an SSH child and its stderr.
#[derive(Clone)]
pub struct SshProcess {
    commands: mpsc::Sender<FailureReply>,
}

impl SshStream {
    /// Starts `ssh destination executable server stdio`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Ssh`] when the executable cannot be quoted or the SSH
    /// process cannot be started.
    pub fn spawn(destination: &str, executable: Option<&str>) -> Result<(Self, SshProcess)> {
        let executable =
            shlex::try_quote(executable.unwrap_or("viz")).map_err(|error| Error::Ssh {
                message: format!("invalid remote executable: {error}"),
                permanent: true,
            })?;
        let mut child = Self::command(destination, &executable)
            .spawn()
            .map_err(|error| Error::Ssh {
                message: format!("starting ssh for {destination}: {error}"),
                permanent: matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ),
            })?;
        let stdin = child.stdin.take().expect("piped SSH stdin");
        let stdout = child.stdout.take().expect("piped SSH stdout");
        let pipe = child.stderr.take().expect("piped SSH stderr");
        let (commands, receiver) = mpsc::channel(1);
        tokio::spawn(
            SshChild {
                child,
                stderr: tokio::spawn(SshChild::capture_stderr(pipe)),
                commands: receiver,
            }
            .supervise(),
        );
        let process = SshProcess { commands };
        Ok((
            Self {
                stdout,
                stdin: Some(stdin),
                _process: process.clone(),
            },
            process,
        ))
    }

    /// Builds the non-interactive SSH command used for every remote connection.
    fn command(destination: &str, executable: &str) -> Command {
        let mut command = Command::new("ssh");
        command.args([
            "-T",
            "-e",
            "none",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
        ]);
        #[cfg(unix)]
        command.process_group(0);
        command
            .args(["--", destination, &format!("{executable} server stdio")])
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }
}

impl SshProcess {
    /// Explains a failed handshake with the SSH exit status and stderr tail.
    ///
    /// Kills the child first so a hung SSH process cannot delay the error. A
    /// missing remote executable (exit 127), rejected host key, or failed
    /// authentication is marked permanent; those need the user to fix the
    /// remote configuration rather than retry.
    pub async fn failure(self, destination: &str, detail: &str) -> Error {
        let (reply, response) = oneshot::channel();
        if self.commands.send(reply).await.is_err() {
            return Error::Ssh {
                message: format!("{destination}: {detail}"),
                permanent: false,
            };
        }
        let (status, stderr) = response.await.unwrap_or_default();
        let diagnostic = String::from_utf8_lossy(&stderr);
        let diagnostic = diagnostic.trim();
        let lower = diagnostic.to_ascii_lowercase();
        let permanent = status.is_some_and(|status| status.code() == Some(127))
            || [
                "host key verification failed",
                "permission denied",
                "authentication failed",
                "command not found",
                "remote host identification has changed",
            ]
            .iter()
            .any(|text| lower.contains(text))
            || lower
                .lines()
                .any(|line| line.contains("command ") && line.contains(" not found"));
        let message = if diagnostic.is_empty() {
            status.map_or_else(
                || format!("{destination}: {detail}"),
                |status| format!("{destination}: {detail} ({status})"),
            )
        } else {
            format!("{destination}: {detail}: {diagnostic}")
        };
        Error::Ssh { message, permanent }
    }
}

/// Owns one SSH child, killing and reaping it on failure or when every handle
/// is dropped.
struct SshChild {
    child: Child,
    /// Reads the child's stderr while the connection is open.
    stderr: JoinHandle<Vec<u8>>,
    /// Asks for the failure diagnosis; dropping the last handle ends the task.
    commands: mpsc::Receiver<FailureReply>,
}

impl SshChild {
    /// Reads stderr until EOF, keeping only the most recent [`STDERR_LIMIT`]
    /// bytes.
    async fn capture_stderr(mut pipe: ChildStderr) -> Vec<u8> {
        let mut tail = Vec::new();
        let mut bytes = [0; 1024];
        while let Ok(size @ 1..) = pipe.read(&mut bytes).await {
            let excess = (tail.len() + size).saturating_sub(STDERR_LIMIT);
            tail.drain(..excess);
            tail.extend_from_slice(&bytes[..size]);
        }
        tail
    }

    /// Kills and reaps the child, then answers the waiting failure diagnosis.
    async fn supervise(mut self) {
        let Some(reply) = self.commands.recv().await else {
            return;
        };
        if let Err(error) = self.child.start_kill() {
            tracing::debug!(%error, "killing the SSH process");
        }
        let status = timeout(Duration::from_millis(250), self.child.wait())
            .await
            .ok()
            .and_then(std::result::Result::ok);
        let stderr = timeout(Duration::from_millis(350), self.stderr)
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .unwrap_or_default();
        if reply.send((status, stderr)).is_err() {
            tracing::debug!("SSH failure had no waiter");
        }
    }
}

impl AsyncRead for SshStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().stdin.as_mut().map_or_else(
            || {
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the SSH input has already been shut down",
                )))
            },
            |stdin| Pin::new(stdin).poll_write(cx, buf),
        )
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .stdin
            .as_mut()
            .map_or(Poll::Ready(Ok(())), |stdin| Pin::new(stdin).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let Some(mut stdin) = this.stdin.take() else {
            return Poll::Ready(Ok(()));
        };
        match Pin::new(&mut stdin).poll_shutdown(cx) {
            Poll::Ready(result) => Poll::Ready(result),
            Poll::Pending => {
                this.stdin = Some(stdin);
                Poll::Pending
            }
        }
    }
}
