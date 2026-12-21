//! Spawned `viz server` process lifecycle for black-box tests and dev
//! sandboxes.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    os::unix::{net::UnixStream, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use viz_config::DEV_SANDBOX_ENV;

use crate::{
    process::{ProcessIdentity, group_alive, send_group_signal},
    sandbox::{SandboxDir, configure_command_with_env, prepare_layout},
};

const STARTUP: Duration = Duration::from_secs(15);
const SHUTDOWN: Duration = Duration::from_secs(5);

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
                    Err(_) => break,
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
        if send_group_signal(pgid, libc::SIGKILL).is_err() && !reaped {
            let _ignored = daemon.kill();
        }
        if !reaped {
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
            if UnixStream::connect(&self.socket).is_ok() {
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

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
