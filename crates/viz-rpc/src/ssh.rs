//! OpenSSH stdio streams and bounded handshake diagnostics.

use std::{
    io,
    pin::Pin,
    process::Stdio,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, Join, ReadBuf, join},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    task::JoinHandle,
    time::timeout,
};

use crate::{Error, Result};

/// The last part of SSH's standard error kept for handshake diagnostics.
const STDERR_LIMIT: usize = 8192;

/// One SSH child's standard input and output, joined into a byte stream.
///
/// Keeping the process handle alive here means dropping the stream also drops
/// the SSH child (`kill_on_drop`), while [`SshProcess`] clones can still
/// explain a failed handshake.
pub struct SshStream {
    io: Join<ChildStdout, ChildStdin>,
    _process: SshProcess,
}

/// The one stderr capture task, taken when a handshake fails.
type StderrCapture = Arc<Mutex<Option<JoinHandle<Vec<u8>>>>>;

/// A cloneable handle to an SSH child and its captured stderr.
#[derive(Clone)]
pub struct SshProcess {
    /// Shared so a failed handshake can kill and reap the child.
    child: Arc<Mutex<Child>>,
    /// The stderr reader task, taken once to collect the tail.
    stderr: StderrCapture,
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
        let mut child = ssh_command(destination, &executable)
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
        let process = SshProcess {
            child: Arc::new(Mutex::new(child)),
            stderr: Arc::new(Mutex::new(Some(tokio::spawn(capture(pipe))))),
        };
        Ok((
            Self {
                io: join(stdout, stdin),
                _process: process.clone(),
            },
            process,
        ))
    }
}

/// Builds the non-interactive SSH command used for every remote connection.
fn ssh_command(destination: &str, executable: &str) -> Command {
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

impl SshProcess {
    /// Explains a failed handshake with the SSH exit status and stderr tail.
    ///
    /// Kills the child first so a hung SSH process cannot delay the error. A
    /// missing remote executable (exit 127), rejected host key, or failed
    /// authentication is marked permanent; those need the user to fix the
    /// remote configuration rather than retry.
    pub async fn failure(self, destination: &str, detail: &str) -> Error {
        let mut child = self.child.lock().await;
        if let Err(error) = child.start_kill() {
            tracing::debug!(error = %error, "killing the SSH process");
        }
        drop(child);
        let stderr = self.stderr.lock().await.take();
        let wait = async {
            let mut child = self.child.lock().await;
            child.wait().await
        };
        let (status, stderr) =
            tokio::join!(timeout(Duration::from_millis(250), wait), drain(stderr),);
        let status = status.ok().and_then(std::result::Result::ok);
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

/// Waits briefly for the stderr reader task, returning no tail on timeout.
async fn drain(handle: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
    match handle {
        Some(handle) => timeout(Duration::from_millis(350), handle)
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// Reads stderr until EOF, keeping only the most recent [`STDERR_LIMIT`] bytes.
async fn capture(mut pipe: ChildStderr) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut bytes = [0; 1024];
    while let Ok(size @ 1..) = pipe.read(&mut bytes).await {
        let excess = (tail.len() + size).saturating_sub(STDERR_LIMIT);
        tail.drain(..excess);
        tail.extend_from_slice(&bytes[..size]);
    }
    tail
}

impl AsyncRead for SshStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
