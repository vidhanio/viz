//! OpenSSH stdio streams and bounded upgrade diagnostics.

use std::{
    io,
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, Join, ReadBuf, join},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex as AsyncMutex,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::tungstenite::{Error as WebSocketError, error::ProtocolError};

use crate::{Error, Result};

const STDERR_LIMIT: usize = 8192;

pub struct SshStream {
    io: Join<ChildStdout, ChildStdin>,
    _process: Arc<SshProcess>,
}

pub struct SshProcess {
    child: AsyncMutex<Child>,
    stderr: Arc<Mutex<Vec<u8>>>,
    reader: AsyncMutex<JoinHandle<()>>,
}

impl SshStream {
    pub fn spawn(destination: &str, executable: Option<&str>) -> Result<(Self, Arc<SshProcess>)> {
        let executable =
            shlex::try_quote(executable.unwrap_or("viz-server")).map_err(|error| Error::Ssh {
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
            .args(["--", destination, &format!("{executable} stdio")])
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
        let mut pipe = child.stderr.take().expect("piped SSH stderr");
        let stderr = Arc::new(Mutex::new(Vec::<u8>::new()));
        let tail = Arc::clone(&stderr);
        let reader = tokio::spawn(async move {
            let mut bytes = [0; 1024];
            while let Ok(size @ 1..) = pipe.read(&mut bytes).await {
                let mut tail = tail.lock().expect("SSH stderr lock poisoned");
                let excess = (tail.len() + size).saturating_sub(STDERR_LIMIT);
                tail.drain(..excess);
                tail.extend_from_slice(&bytes[..size]);
            }
        });
        let process = Arc::new(SshProcess {
            child: AsyncMutex::new(child),
            stderr,
            reader: AsyncMutex::new(reader),
        });
        Ok((
            Self {
                io: join(stdout, stdin),
                _process: Arc::clone(&process),
            },
            process,
        ))
    }
}

impl SshProcess {
    pub async fn upgrade_error(&self, destination: &str, error: WebSocketError) -> Error {
        let status = timeout(Duration::from_millis(250), async {
            self.child.lock().await.wait().await
        })
        .await
        .ok()
        .and_then(std::result::Result::ok);
        let _ = timeout(Duration::from_millis(100), async {
            (&mut *self.reader.lock().await).await
        })
        .await;
        let stderr = {
            let tail = self.stderr.lock().expect("SSH stderr lock poisoned");
            String::from_utf8_lossy(&tail).into_owned()
        };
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
                "could not resolve hostname",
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
            error.to_string()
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

impl Drop for SshProcess {
    fn drop(&mut self) {
        self.reader.get_mut().abort();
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

    let directory = viz_config::runtime_dir()?.join("viz");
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
