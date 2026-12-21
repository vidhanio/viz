//! Spawned `viz server` process lifecycle for black-box tests and dev
//! sandboxes.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read as _, Write as _},
    os::unix::{net::UnixStream, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use viz_config::DEV_SANDBOX_ENV;
use viz_protocol::{Hello, PROTOCOL_VERSION, Request, Response, WireMessage, methods};

use crate::{
    process::{ProcessIdentity, group_alive, send_group_signal},
    sandbox::{SandboxDir, configure_command_with_env, prepare_layout},
};

const STARTUP: Duration = Duration::from_secs(15);
const SHUTDOWN: Duration = Duration::from_secs(5);
const HELLO_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_HELLO_FRAME_BYTES: usize = 1024 * 1024;

/// A running `viz server --config <sandbox>/config.toml` process.
///
/// The daemon receives a clean isolated environment and is stopped gracefully
/// on drop (`SIGTERM`, bounded wait, `SIGKILL` fallback).
#[derive(Debug)]
pub struct DaemonProcess {
    binary: PathBuf,
    root: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    extra_env: BTreeMap<String, OsString>,
    child: Option<Child>,
}

impl DaemonProcess {
    /// Spawns `viz_binary server` for `sandbox` and waits for socket readiness.
    ///
    /// # Errors
    /// Returns an error if the sandbox layout or log cannot be created, the
    /// daemon exits early, or it does not bind its socket before timeout.
    pub fn spawn(viz_binary: &Path, sandbox: &SandboxDir) -> Result<Self> {
        Self::spawn_with_env(viz_binary, sandbox, &BTreeMap::new())
    }

    /// Spawns `viz_binary server` with selected forwarded environment
    /// variables in addition to the isolated sandbox environment.
    ///
    /// # Errors
    /// Returns an error if the sandbox layout or log cannot be created, the
    /// daemon exits early, or it does not bind its socket before timeout.
    pub fn spawn_with_env(
        viz_binary: &Path,
        sandbox: &SandboxDir,
        extra_env: &BTreeMap<String, OsString>,
    ) -> Result<Self> {
        sandbox.prepare_layout()?;
        let mut daemon = Self {
            binary: viz_binary.to_path_buf(),
            root: sandbox.path().to_path_buf(),
            config: sandbox.config_path(),
            socket: sandbox.default_socket()?,
            log: sandbox.log_path(),
            extra_env: extra_env.clone(),
            child: None,
        };
        daemon.start()?;
        Ok(daemon)
    }

    /// The daemon's PID, if running.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Path to `config.toml` used by this daemon.
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.config
    }

    /// Path to the daemon's Unix socket.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Path to `server.log`.
    #[must_use]
    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// Abruptly crashes the daemon with `SIGKILL` without graceful shutdown.
    ///
    /// # Errors
    /// Returns an error if the daemon was not running or cannot be reaped.
    pub fn crash(&mut self) -> Result<()> {
        let mut daemon = self.child.take().context("daemon was not running")?;
        if send_group_signal(daemon.id(), libc::SIGKILL).is_err() {
            let _ignored = daemon.kill();
        }
        daemon.wait().context("reap crashed daemon")?;
        Ok(())
    }

    /// Stops the daemon if running and starts a fresh process on the same
    /// sandbox configuration.
    ///
    /// # Errors
    /// Returns an error if stopping or starting fails.
    pub fn restart(&mut self) -> Result<()> {
        if self.child.is_some() {
            self.stop();
        }
        self.start()
    }

    /// Gracefully stops the daemon (`SIGTERM`, bounded wait, `SIGKILL`
    /// fallback). Safe to call more than once.
    pub fn stop(&mut self) {
        let Some(mut daemon) = self.child.take() else {
            return;
        };
        let pgid = daemon.id();
        let _ignored = send_group_signal(pgid, libc::SIGTERM);
        let deadline = Instant::now() + SHUTDOWN;
        let mut reaped = false;
        loop {
            if !reaped {
                match daemon.try_wait() {
                    Ok(Some(_status)) => reaped = true,
                    Ok(None) => {}
                    Err(_) => {
                        reaped = true;
                        break;
                    }
                }
            }
            if reaped && !group_alive(pgid) {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if !reaped {
            // The unreaped leader keeps the process group id pinned, so the
            // group SIGKILL cannot hit a recycled PID.
            if send_group_signal(pgid, libc::SIGKILL).is_err() {
                let _ignored = daemon.kill();
            }
            let _ignored = daemon.wait();
        }
    }

    /// Detaches the running daemon from this handle, returning its verified
    /// process identity.
    ///
    /// The process keeps running after the caller exits; stop it later with
    /// [`crate::stop_process`].
    ///
    /// # Errors
    /// Returns an error if the daemon was not running or its start time
    /// cannot be captured.
    pub fn detach(mut self) -> Result<ProcessIdentity> {
        let daemon = self.child.take().context("daemon was not running")?;
        let identity = ProcessIdentity::capture(daemon.id())?;
        drop(daemon);
        Ok(identity)
    }

    fn start(&mut self) -> Result<()> {
        prepare_layout(&self.root)?;
        let log = File::create(&self.log)
            .with_context(|| format!("create daemon log {}", self.log.display()))?;
        let mut command = self.command();
        command
            .arg("--config")
            .arg(&self.config)
            .arg("server")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().context("clone daemon log")?))
            .stderr(Stdio::from(log));
        command.process_group(0);
        let child = command
            .spawn()
            .with_context(|| format!("spawn {} server", self.binary.display()))?;
        self.child = Some(child);
        self.wait_ready()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        configure_command_with_env(&self.root, &mut command, &self.binary, &self.extra_env);
        command.env(DEV_SANDBOX_ENV, "1");
        command
    }

    fn wait_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + STARTUP;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let probe_timeout = remaining.min(HELLO_PROBE_TIMEOUT);
            if !probe_timeout.is_zero() && probe_hello(&self.socket, probe_timeout).is_ok() {
                return Ok(());
            }
            let status = self
                .child
                .as_mut()
                .context("daemon was not spawned")?
                .try_wait()
                .context("check daemon")?;
            if let Some(status) = status {
                self.child = None;
                bail!(
                    "viz server exited early with {status}; log:\n{}",
                    self.log_text()
                );
            }
            if Instant::now() >= deadline {
                bail!(
                    "viz server did not bind {}; log:\n{}",
                    self.socket.display(),
                    self.log_text()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

/// Connects to `socket` and completes one bounded typed `Hello` handshake.
///
/// # Errors
/// Returns an error if the socket cannot be reached, the peer does not answer
/// within `timeout`, or the reply is not a matching `Hello`.
pub fn probe_hello(socket: &Path, timeout: Duration) -> Result<Hello> {
    let deadline = Instant::now() + timeout;
    let _initial = remaining(deadline)?;
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("connect to daemon socket {}", socket.display()))?;
    let request = WireMessage::Request {
        id: 1,
        request: Request::Hello(methods::Hello {
            protocol_version: PROTOCOL_VERSION,
        }),
    };
    let payload = serde_json::to_vec(&request).context("encode daemon hello request")?;
    let length = u32::try_from(payload.len()).context("daemon hello request length")?;
    write_all_until(&mut stream, &length.to_be_bytes(), deadline)?;
    write_all_until(&mut stream, &payload, deadline)?;
    let mut length = [0_u8; 4];
    read_exact_until(&mut stream, &mut length, deadline)?;
    let length = usize::try_from(u32::from_be_bytes(length)).context("daemon hello length")?;
    if length == 0 || length > MAX_HELLO_FRAME_BYTES {
        bail!("invalid daemon hello response length {length}");
    }
    let mut payload = vec![0_u8; length];
    read_exact_until(&mut stream, &mut payload, deadline)?;
    let message: WireMessage =
        serde_json::from_slice(&payload).context("decode daemon hello response")?;
    let WireMessage::Response { id: 1, result } = message else {
        bail!("unexpected wire message in daemon hello response");
    };
    let Response::Hello(hello) =
        result.map_err(|error| anyhow::anyhow!("daemon hello: {error}"))?
    else {
        bail!("unexpected response to daemon hello");
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        bail!(
            "daemon speaks protocol {}, expected {PROTOCOL_VERSION}",
            hello.protocol_version
        );
    }
    Ok(hello)
}

fn remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("daemon hello timed out");
    }
    Ok(remaining)
}

fn write_all_until(stream: &mut UnixStream, mut bytes: &[u8], deadline: Instant) -> Result<()> {
    while !bytes.is_empty() {
        let timeout = remaining(deadline)?;
        stream
            .set_write_timeout(Some(timeout))
            .context("set daemon hello write timeout")?;
        match stream.write(bytes) {
            Ok(0) => bail!("daemon closed connection during hello write"),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                bail!("daemon hello timed out");
            }
            Err(error) => return Err(error).context("write daemon hello"),
        }
    }
    Ok(())
}

fn read_exact_until(
    stream: &mut UnixStream,
    mut buffer: &mut [u8],
    deadline: Instant,
) -> Result<()> {
    while !buffer.is_empty() {
        let timeout = remaining(deadline)?;
        stream
            .set_read_timeout(Some(timeout))
            .context("set daemon hello read timeout")?;
        match stream.read(buffer) {
            Ok(0) => bail!("daemon closed connection during hello read"),
            Ok(read) => {
                let (_, rest) = buffer.split_at_mut(read);
                buffer = rest;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                bail!("daemon hello timed out");
            }
            Err(error) => return Err(error).context("read daemon hello"),
        }
    }
    Ok(())
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
