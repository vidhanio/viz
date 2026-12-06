//! OpenSSH stdio streams and bounded upgrade diagnostics.

use std::{
    io,
    pin::Pin,
    process::{ExitStatus, Stdio},
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, Join, ReadBuf, join},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_tungstenite::tungstenite::{Error as WebSocketError, error::ProtocolError};

use crate::{Error, Result};

const STDERR_LIMIT: usize = 8192;

pub struct SshStream {
    io: Join<ChildStdout, ChildStdin>,
    _process: SshProcess,
}

#[derive(Clone)]
pub struct SshProcess {
    diagnostics: mpsc::Sender<oneshot::Sender<Diagnostics>>,
}

struct Diagnostics {
    status: Option<ExitStatus>,
    stderr: Vec<u8>,
}

impl SshStream {
    pub fn spawn(destination: &str, executable: Option<&str>) -> Result<(Self, SshProcess)> {
        let executable =
            shlex::try_quote(executable.unwrap_or("viz")).map_err(|error| Error::Ssh {
                message: format!("invalid remote executable: {error}"),
                permanent: true,
            })?;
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
        {
            command.process_group(0);
            if let Some(path) = control_path() {
                command.args([
                    "-o",
                    "ControlMaster=auto",
                    "-o",
                    &path,
                    "-o",
                    "ControlPersist=60",
                ]);
            }
        }
        let mut child = command
            .args(["--", destination, &format!("{executable} server stdio")])
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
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
        let (diagnostics, requests) = mpsc::channel(1);
        let process = SshProcess { diagnostics };
        tokio::spawn(supervise(child, pipe, requests));
        Ok((
            Self {
                io: join(stdout, stdin),
                _process: process.clone(),
            },
            process,
        ))
    }
}

impl SshProcess {
    pub async fn upgrade_error(self, destination: &str, error: WebSocketError) -> Error {
        let (reply, result) = oneshot::channel();
        self.diagnostics
            .send(reply)
            .await
            .expect("the SSH task lives while its handle is held");
        let Diagnostics { status, stderr } =
            result.await.expect("the SSH task returns diagnostics");
        let stderr = String::from_utf8_lossy(&stderr);
        let diagnostic = stderr.trim();
        let lower = diagnostic.to_ascii_lowercase();
        let unexpected = matches!(
            error,
            WebSocketError::Protocol(
                ProtocolError::HttparseError(_) | ProtocolError::WrongHttpVersion
            )
        );
        let permanent = unexpected
            || status.is_some_and(|status| status.code() == Some(127))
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
        let detail = if unexpected {
            "unexpected non-HTTP output before the WebSocket upgrade".to_owned()
        } else {
            crate::report(&error)
        };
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

/// The stream owns stdin and stdout. The process task owns the child and
/// drains stderr until the stream is dropped or the failed dial requests its
/// tail.
async fn supervise(
    mut child: Child,
    mut pipe: ChildStderr,
    mut requests: mpsc::Receiver<oneshot::Sender<Diagnostics>>,
) {
    let mut stderr = Vec::new();
    let mut pipe_open = true;
    let reply = loop {
        tokio::select! {
            request = requests.recv() => match request {
                Some(reply) => break reply,
                None => return,
            },
            open = capture_stderr(&mut pipe, &mut stderr), if pipe_open => pipe_open = open,
        }
    };
    let (status, _) = tokio::join!(
        timeout(Duration::from_millis(250), child.wait()),
        timeout(Duration::from_millis(350), async {
            while pipe_open {
                pipe_open = capture_stderr(&mut pipe, &mut stderr).await;
            }
        }),
    );
    let _ = reply.send(Diagnostics {
        status: status.ok().and_then(std::result::Result::ok),
        stderr,
    });
}

async fn capture_stderr(pipe: &mut ChildStderr, tail: &mut Vec<u8>) -> bool {
    let mut bytes = [0; 1024];
    if let Ok(size @ 1..) = pipe.read(&mut bytes).await {
        let excess = (tail.len() + size).saturating_sub(STDERR_LIMIT);
        tail.drain(..excess);
        tail.extend_from_slice(&bytes[..size]);
        true
    } else {
        false
    }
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

#[cfg(unix)]
fn control_path() -> Option<String> {
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    };

    let directory = viz_config::runtime_dir()?;
    let prefix = directory.join("ssh-");
    let prefix = prefix.to_str().filter(|path| {
        !path
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\' | '$'))
    })?;
    if !directory.is_absolute() || prefix.len() + 40 + 17 > viz_config::MAX_UNIX_SOCKET_PATH {
        return None;
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .ok()?;
    let metadata = fs::symlink_metadata(&directory).ok()?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::getuid().as_raw()
        || metadata.mode() & 0o777 != 0o700
    {
        return None;
    }
    Some(format!("ControlPath={}%C", prefix.replace('%', "%%")))
}
