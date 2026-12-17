//! Isolated daemon + real `viz` binary harness for the E2E tests.

use std::{
    fs,
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{net::UnixStream, process::CommandExt as _},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use tempfile::TempDir;

const STARTUP: Duration = Duration::from_secs(15);
const SHUTDOWN: Duration = Duration::from_secs(5);

pub struct Sandbox {
    dir: TempDir,
    config: PathBuf,
    socket: PathBuf,
    work: PathBuf,
    log: PathBuf,
    daemon: Option<Child>,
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
        let dir = tempfile::tempdir().context("create temp directory")?;
        let root = dir.path();
        let socket = root.join("rpc.sock");
        let state = root.join("state");
        let work = root.join("work");
        fs::create_dir(&work).context("create work directory")?;
        for subdir in ["home", "xdg-config", "xdg-state", "xdg-runtime"] {
            fs::create_dir(root.join(subdir)).context("create sandbox directory")?;
        }
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
        let config = root.join("config.toml");
        let mut harness_args = Self::coverage_env()
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>();
        harness_args.push("python3".to_owned());
        harness_args.push(
            fixture
                .to_str()
                .context("fixture path is not UTF-8")?
                .to_owned(),
        );
        let harness_args = harness_args
            .iter()
            .map(serde_json::to_string)
            .collect::<std::result::Result<Vec<_>, _>>()?
            .join(", ");
        let text = format!(
            "[server]\nenvironment = {}\nsocket = {}\nstate_dir = {}\n\n\
             [server.harnesses.echo]\nname = \"Echo fixture\"\ncommand = \"env\"\nargs = [{}]\n",
            serde_json::to_string(environment)?,
            toml_string(&socket)?,
            toml_string(&state)?,
            harness_args,
        );
        fs::write(&config, text).context("write sandbox config")?;
        let log = root.join("server.log");
        Ok(Self {
            dir,
            config,
            socket,
            work,
            log,
            daemon: None,
        })
    }

    fn spawn_daemon(&mut self) -> Result<()> {
        let log = fs::File::create(&self.log).context("create daemon log")?;
        let mut command = self.base_command();
        command.arg("--config").arg(&self.config).arg("server");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        self.daemon = Some(command.spawn().context("spawn viz server")?);
        self.wait_ready()
    }

    pub fn crash(&mut self) -> Result<()> {
        let mut daemon = self.daemon.take().context("daemon was not running")?;
        daemon.kill().context("kill daemon")?;
        daemon.wait().context("reap daemon")?;
        Ok(())
    }

    /// `$PATH` led by the `viz` under test, so harnesses (which inherit the
    /// daemon's `$PATH`) run it as an agent runs an installed `viz`.
    fn path_with_viz() -> std::ffi::OsString {
        let viz = Path::new(env!("CARGO_BIN_EXE_viz"));
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let dirs = viz
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .chain(std::env::split_paths(&inherited));
        std::env::join_paths(dirs).unwrap_or(inherited)
    }

    /// Coverage instrumentation environment inherited by child processes;
    /// empty outside coverage runs.
    fn coverage_env() -> Vec<(String, String)> {
        std::env::vars_os()
            .filter_map(|(name, value)| {
                let name = name.into_string().ok()?;
                let value = value.into_string().ok()?;
                (name == "LLVM_PROFILE_FILE" || name.starts_with("CARGO_LLVM_COV"))
                    .then_some((name, value))
            })
            .collect()
    }

    #[expect(
        unsafe_code,
        reason = "SIGTERM requests a graceful daemon exit so coverage profiles flush"
    )]
    fn stop_daemon(&mut self) {
        let Some(mut daemon) = self.daemon.take() else {
            return;
        };
        if let Ok(pid) = i32::try_from(daemon.id()) {
            // SAFETY: `pid` belongs to the live child still owned by this
            // sandbox.
            let _ignored = unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        let deadline = Instant::now() + SHUTDOWN;
        loop {
            match daemon.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25));
                }
                _ => break,
            }
        }
        let _ignored = daemon.kill();
        let _ignored = daemon.wait();
    }

    pub fn restart(&mut self) -> Result<()> {
        self.spawn_daemon()
    }

    fn wait_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + STARTUP;
        loop {
            if UnixStream::connect(&self.socket).is_ok() {
                return Ok(());
            }
            let daemon = self.daemon.as_mut().context("daemon was not spawned")?;
            if let Some(status) = daemon.try_wait().context("check daemon")? {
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

    fn base_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_viz"));
        command.current_dir(&self.work);
        command.env_clear();
        let root = self.dir.path();
        command.env("HOME", root.join("home"));
        command.env("XDG_CONFIG_HOME", root.join("xdg-config"));
        command.env("XDG_STATE_HOME", root.join("xdg-state"));
        command.env("XDG_RUNTIME_DIR", root.join("xdg-runtime"));
        command.env("PATH", Self::path_with_viz());
        for (name, value) in Self::coverage_env() {
            command.env(name, value);
        }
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
            .path()
            .join("state/client/drafts")
            .join(format!("{thread}.md"))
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

    pub fn mcp(&self, thread: &str) -> Result<McpProcess> {
        let log = fs::OpenOptions::new()
            .append(true)
            .open(&self.log)
            .context("open daemon log for mcp stderr")?;
        let mut command = self.base_command();
        command
            .arg("--config")
            .arg(&self.config)
            .arg("mcp")
            .arg("--thread")
            .arg(thread);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log));
        let mut child = command.spawn().context("spawn viz mcp")?;
        let stdin = child.stdin.take().context("mcp stdin")?;
        let stdout = child.stdout.take().context("mcp stdout")?;
        Ok(McpProcess {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            next: 0,
        })
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.stop_daemon();
    }
}

pub struct McpProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl McpProcess {
    pub fn request(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let stdin = self.stdin.as_mut().context("mcp stdin is closed")?;
        writeln!(stdin, "{}", serde_json::to_string(&request)?)?;
        stdin.flush()?;
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line)?;
            ensure!(read > 0, "viz mcp closed before answering {method}");
            let reply: Value = serde_json::from_str(&line)?;
            if reply.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(reply);
            }
        }
    }

    pub fn notify(&mut self, method: &str) -> Result<()> {
        let notification = serde_json::json!({"jsonrpc": "2.0", "method": method});
        let stdin = self.stdin.as_mut().context("mcp stdin is closed")?;
        writeln!(stdin, "{}", serde_json::to_string(&notification)?)?;
        stdin.flush()?;
        Ok(())
    }

    pub fn close(mut self) -> Result<()> {
        drop(self.stdin.take());
        let status = self.child.wait().context("wait for viz mcp")?;
        ensure!(status.success(), "viz mcp exited with {status}");
        Ok(())
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

fn toml_string(value: &Path) -> Result<String> {
    let text = value.to_str().context("sandbox path is not UTF-8")?;
    Ok(serde_json::to_string(text)?)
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
