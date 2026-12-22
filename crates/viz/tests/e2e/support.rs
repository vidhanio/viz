//! Isolated daemon + real `viz` binary harness for the E2E tests.

use std::{
    fs,
    io::{self, Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use viz_testkit::{DaemonProcess, SandboxConfig, SandboxDir, mock_acp_harness};

pub struct Sandbox {
    dir: SandboxDir,
    config: PathBuf,
    socket: PathBuf,
    work: PathBuf,
    daemon: Option<DaemonProcess>,
}

impl Sandbox {
    pub fn start() -> Result<Self> {
        Self::start_configured("test", |_root| Ok(String::new()))
    }

    pub fn start_with_extra(extra: &str) -> Result<Self> {
        let extra = extra.to_owned();
        Self::start_configured("test", move |_root| Ok(extra))
    }

    pub fn start_configured(
        environment: &str,
        build_extra: impl FnOnce(&Path) -> Result<String>,
    ) -> Result<Self> {
        let mut sandbox = Self::new(environment)?;
        let extra = build_extra(sandbox.dir.path())?;
        if !extra.is_empty() {
            sandbox.append_config(&format!("\n{extra}"))?;
        }
        sandbox.spawn_daemon()?;
        Ok(sandbox)
    }

    fn new(environment: &str) -> Result<Self> {
        let dir = SandboxDir::ephemeral().context("create temp directory")?;
        let config = dir.config_path();
        let socket = dir.default_socket()?;
        let work = dir.work_dir();
        SandboxConfig::builder(environment, &dir)
            .probe_settle_ms(20)
            .harness(mock_acp_harness("echo", "Echo fixture", &[]))
            .build()
            .write(&config)?;
        Ok(Self {
            dir,
            config,
            socket,
            work,
            daemon: None,
        })
    }

    /// A `[server.harnesses.<id>]` table running the echo fixture with
    /// `fixture_args`, for configs that declare more than the default `echo`.
    pub fn fixture_harness(id: &str, name: &str, fixture_args: &[&str]) -> Result<String> {
        mock_acp_harness(id, name, fixture_args).to_toml()
    }

    fn spawn_daemon(&mut self) -> Result<()> {
        let binary = Path::new(env!("CARGO_BIN_EXE_viz"));
        self.daemon = Some(DaemonProcess::spawn(binary, &self.dir)?);
        Ok(())
    }

    pub fn crash(&mut self) -> Result<()> {
        self.daemon
            .as_mut()
            .context("daemon was not running")?
            .crash()
    }

    pub fn restart(&mut self) -> Result<()> {
        self.daemon
            .as_mut()
            .context("daemon was not spawned")?
            .restart()
    }

    fn base_command(&self) -> Command {
        let binary = Path::new(env!("CARGO_BIN_EXE_viz"));
        let mut command = Command::new(binary);
        self.dir.configure_command(&mut command, binary);
        command
    }

    pub fn config_path(&self) -> &Path {
        &self.config
    }

    pub fn work(&self) -> &Path {
        &self.work
    }

    pub fn work_str(&self) -> String {
        self.work.to_string_lossy().into_owned()
    }

    pub fn draft_path(&self, thread: &str) -> PathBuf {
        self.dir
            .state_dir()
            .join("client/drafts")
            .join(format!("thread-local-{thread}.json"))
    }

    pub fn endpoint(&self) -> Result<String> {
        Ok(format!(
            "unix:{}",
            self.socket.to_str().context("socket UTF-8")?
        ))
    }

    pub fn append_config(&self, extra: &str) -> Result<()> {
        let mut text = fs::read_to_string(&self.config)?;
        text.push_str(extra);
        fs::write(&self.config, text).context("update sandbox config")?;
        Ok(())
    }

    pub fn add_environment(&self, name: &str, target: &Self) -> Result<()> {
        let endpoint = serde_json::to_string(&target.endpoint()?)?;
        self.append_config(&format!("\n[environments.{name}]\nendpoint = {endpoint}\n"))
    }

    pub fn add_local_alias(&self, name: &str) -> Result<()> {
        self.append_config(&format!("\n[environments.{name}]\nendpoint = \"local\"\n"))
    }

    pub fn launch(&self, work: &str) -> Result<String> {
        let detail = self.json(&["thread", "launch", "--cwd", work])?;
        Ok(detail["summary"]["id"]
            .as_str()
            .context("thread id")?
            .to_owned())
    }

    #[expect(
        unsafe_code,
        clippy::undocumented_unsafe_blocks,
        clippy::too_many_lines,
        reason = "spawning a real PTY requires openpty/termios libc calls"
    )]
    pub fn spawn_tui_pty(&self, thread: &str, env: &[(&str, &str)]) -> Result<PtySession> {
        let (mut master_fd, mut slave_fd) = (0, 0);
        // SAFETY: openpty initializes both descriptors on success.
        let rc = unsafe {
            libc::openpty(
                &raw mut master_fd,
                &raw mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        ensure!(rc == 0, "openpty: {}", io::Error::last_os_error());
        // SAFETY: successful openpty returned owned file descriptors.
        let master = unsafe { fs::File::from_raw_fd(master_fd) };
        // SAFETY: successful openpty returned owned file descriptors.
        let slave = unsafe { fs::File::from_raw_fd(slave_fd) };
        // SAFETY: termios is plain old data; tcgetattr fills it.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: slave is a valid pty descriptor and original is writable.
        ensure!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), &raw mut original) } == 0,
            "tcgetattr: {}",
            io::Error::last_os_error()
        );
        // SAFETY: fcntl reads/writes flags on a valid descriptor.
        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        ensure!(flags >= 0, "fcntl get: {}", io::Error::last_os_error());
        // SAFETY: fcntl sets O_NONBLOCK on the master side.
        ensure!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK,) }
                >= 0,
            "fcntl set: {}",
            io::Error::last_os_error()
        );
        let mut window = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: slave is a valid pty descriptor and window is initialized.
        ensure!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &mut window) } == 0,
            "TIOCSWINSZ: {}",
            io::Error::last_os_error()
        );
        let stdin = slave.try_clone().context("clone pty slave")?;
        let stdout = slave.try_clone().context("clone pty slave")?;
        let stderr = slave.try_clone().context("clone pty slave")?;
        let mut command = self.base_command();
        command
            .arg("--config")
            .arg(&self.config)
            .arg("tui")
            .arg("--thread")
            .arg(thread);
        for (key, value) in env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        // SAFETY: pre_exec runs in the child; setsid and TIOCSCTTY make the
        // pty the controlling terminal for crossterm's event stream.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().context("spawn viz tui on pty")?;
        Ok(PtySession {
            child,
            master,
            slave,
            original,
            output: Vec::new(),
            dsr_answered: false,
            da1_answered: false,
        })
    }

    pub fn command_output(&self, args: &[&str]) -> Result<std::process::Output> {
        self.command(false, args)
            .output()
            .with_context(|| format!("run viz {args:?}"))
    }

    pub fn command_output_with_env(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<std::process::Output> {
        let mut command = self.command(false, args);
        for (key, value) in env {
            command.env(key, value);
        }
        command
            .output()
            .with_context(|| format!("run viz {args:?} with env"))
    }

    pub fn command_output_without_config(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Result<std::process::Output> {
        let mut command = self.base_command();
        command.args(args);
        for (key, value) in env {
            command.env(key, value);
        }
        command
            .output()
            .with_context(|| format!("run viz {args:?} without --config"))
    }

    pub fn spawn_command(&self, args: &[&str]) -> Result<Child> {
        let mut command = self.command(false, args);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
            .spawn()
            .with_context(|| format!("spawn viz {args:?}"))
    }

    fn command(&self, json: bool, args: &[&str]) -> Command {
        let mut command = self.base_command();
        command.arg("--config").arg(&self.config);
        if json {
            command.arg("--json");
        }
        command.args(args);
        command
    }

    pub fn json_status(&self, args: &[&str]) -> Result<(i32, Value)> {
        let output = self
            .command(true, args)
            .output()
            .with_context(|| format!("run viz --json {args:?}"))?;
        let code = output.status.code().unwrap_or(-1);
        let value: Value = serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "parse JSON from viz --json {args:?} (exit {code}); stdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
        Ok((code, value))
    }

    pub fn json(&self, args: &[&str]) -> Result<Value> {
        let (code, value) = self.json_status(args)?;
        ensure!(code == 0, "viz --json {args:?} exited {code}: {value}");
        Ok(value)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            daemon.stop();
        }
    }
}

/// Real terminal client driven through a pseudo-terminal.
pub struct PtySession {
    child: Child,
    master: fs::File,
    slave: fs::File,
    original: libc::termios,
    output: Vec<u8>,
    dsr_answered: bool,
    da1_answered: bool,
}

impl PtySession {
    pub fn drain(&mut self) -> Result<()> {
        let mut buffer = [0u8; 4096];
        loop {
            match self.master.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => self.output.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error).context("read pty output"),
            }
        }
        let contains = |needle: &[u8]| {
            self.output
                .windows(needle.len())
                .any(|window| window == needle)
        };
        if !self.dsr_answered && contains(b"\x1b[6n") {
            self.master
                .write_all(b"\x1b[1;1R")
                .context("answer pty cursor query")?;
            self.dsr_answered = true;
        }
        if !self.da1_answered && contains(b"\x1b[c") {
            self.master
                .write_all(b"\x1b[?1;2c")
                .context("answer pty device attributes")?;
            self.da1_answered = true;
        }
        Ok(())
    }

    pub fn wait_output(&mut self, needle: &[u8], timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain()?;
            if self
                .output
                .windows(needle.len())
                .any(|window| window == needle)
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for terminal output {:?}; got:\n{}",
                    String::from_utf8_lossy(needle),
                    String::from_utf8_lossy(&self.output)
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.master.write_all(bytes).context("write pty input")?;
        self.master.flush().context("flush pty input")?;
        Ok(())
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain()?;
            if let Some(status) = self.child.try_wait().context("poll pty child")? {
                self.drain()?;
                return Ok(status);
            }
            if Instant::now() >= deadline {
                let _ignored = self.child.kill();
                let _ignored = self.child.wait();
                bail!(
                    "timed out waiting for tui exit; output:\n{}",
                    String::from_utf8_lossy(&self.output)
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn output(&self) -> &[u8] {
        &self.output
    }

    #[expect(
        unsafe_code,
        clippy::undocumented_unsafe_blocks,
        reason = "read termios after PTY child exit with libc"
    )]
    pub fn termios_restored(&self) -> Result<bool> {
        // SAFETY: slave is a valid pty descriptor and current is writable.
        let mut current: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: slave is a valid pty descriptor.
        ensure!(
            unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &raw mut current) } == 0,
            "tcgetattr after exit: {}",
            io::Error::last_os_error()
        );
        Ok(current.c_iflag == self.original.c_iflag
            && current.c_oflag == self.original.c_oflag
            && current.c_cflag == self.original.c_cflag
            && current.c_lflag == self.original.c_lflag)
    }
}
