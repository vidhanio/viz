//! Focused real-PTY smoke tests for the end-to-end interactive TUI.

use std::{
    fs,
    io::{self, Read as _, Write as _},
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::{fs::PermissionsExt as _, process::CommandExt as _},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use tempfile::tempdir;

use super::support::Sandbox;

fn wait_file(path: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            bail!("timed out waiting for {}", path.display());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn wait_thread_idle(sandbox: &Sandbox, thread: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let detail = sandbox.json(&["thread", "show", thread])?;
        if detail["summary"]["status"] == "idle" {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for thread idle: {detail}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_draft(path: &Path, expected: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            let value: serde_json::Value = serde_json::from_str(&text)?;
            if value["drafts"][0]["text"] == expected {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for draft {expected:?} in {}",
                path.display()
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct Pty {
    child: Child,
    master: fs::File,
    slave: fs::File,
    original: libc::termios,
    output: Vec<u8>,
    dsr_answered: bool,
    da1_answered: bool,
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _reaped = self.child.wait();
    }
}

impl Pty {
    #[expect(
        unsafe_code,
        clippy::undocumented_unsafe_blocks,
        clippy::too_many_lines,
        reason = "spawning a real PTY requires openpty/termios libc calls and explicit terminal setup"
    )]
    fn spawn(
        sandbox: &Sandbox,
        thread: &str,
        env: &[(&str, &str)],
        cols: u16,
        rows: u16,
    ) -> Result<Self> {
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
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }
                >= 0,
            "fcntl set: {}",
            io::Error::last_os_error()
        );
        let window = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: slave is a valid pty descriptor and window is initialized.
        ensure!(
            unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &window) } == 0,
            "TIOCSWINSZ: {}",
            io::Error::last_os_error()
        );
        let root = sandbox
            .config_path()
            .parent()
            .context("sandbox config parent")?
            .to_path_buf();
        let binary = Path::new(env!("CARGO_BIN_EXE_viz"));
        let mut command = Command::new(binary);
        command.current_dir(root.join("work"));
        command.env_clear();
        command.env("HOME", root.join("home"));
        command.env("XDG_CONFIG_HOME", root.join("xdg-config"));
        command.env("XDG_STATE_HOME", root.join("xdg-state"));
        command.env("XDG_RUNTIME_DIR", root.join("xdg-runtime"));
        command.env("PATH", viz_testkit::path_with_viz(binary));
        command.env_remove("VIZ_THREAD");
        for (name, value) in viz_testkit::coverage_env() {
            command.env(name, value);
        }
        for (name, value) in env {
            command.env(name, value);
        }
        command
            .arg("--config")
            .arg(sandbox.config_path())
            .arg("tui")
            .arg("--thread")
            .arg(thread);
        let stdin = slave.try_clone().context("clone pty slave")?;
        let stdout = slave.try_clone().context("clone pty slave")?;
        let stderr = slave.try_clone().context("clone pty slave")?;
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
        Ok(Self {
            child,
            master,
            slave,
            original,
            output: Vec::new(),
            dsr_answered: false,
            da1_answered: false,
        })
    }

    fn drain(&mut self) -> Result<()> {
        let mut buffer = [0_u8; 4096];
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

    fn wait_output(&mut self, needle: &[u8], timeout: Duration) -> Result<()> {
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

    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.master.write_all(bytes).context("write pty input")?;
        self.master.flush().context("flush pty input")?;
        Ok(())
    }

    #[expect(
        unsafe_code,
        clippy::undocumented_unsafe_blocks,
        reason = "resizing a real PTY requires TIOCSWINSZ ioctl with libc"
    )]
    fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let window = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: slave is a valid pty descriptor and window is initialized.
        ensure!(
            unsafe { libc::ioctl(self.slave.as_raw_fd(), libc::TIOCSWINSZ, &window) } == 0,
            "TIOCSWINSZ resize: {}",
            io::Error::last_os_error()
        );
        Ok(())
    }

    fn wait_exit(&mut self, timeout: Duration) -> Result<std::process::ExitStatus> {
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

    fn output(&self) -> &[u8] {
        &self.output
    }

    #[expect(
        unsafe_code,
        clippy::undocumented_unsafe_blocks,
        reason = "read termios after PTY child exit with libc"
    )]
    fn termios_restored(&self) -> Result<bool> {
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

fn first_escape(output: &[u8], sequence: &[u8]) -> Result<usize> {
    output
        .windows(sequence.len())
        .position(|window| window == sequence)
        .with_context(|| {
            format!(
                "missing terminal escape {sequence:?}; output:\n{}",
                String::from_utf8_lossy(output)
            )
        })
}

fn last_escape(output: &[u8], sequence: &[u8]) -> Result<usize> {
    output
        .windows(sequence.len())
        .rposition(|window| window == sequence)
        .with_context(|| {
            format!(
                "missing terminal escape {sequence:?}; output:\n{}",
                String::from_utf8_lossy(output)
            )
        })
}

fn count_escapes(output: &[u8], sequence: &[u8]) -> usize {
    output
        .windows(sequence.len())
        .filter(|window| *window == sequence)
        .count()
}

fn max_dash_run(output: &[u8]) -> usize {
    let text = String::from_utf8_lossy(output);
    let mut best = 0_usize;
    let mut current = 0_usize;
    for character in text.chars() {
        if character == '─' {
            current = current.saturating_add(1);
            best = best.max(current);
        } else {
            current = 0;
        }
    }
    best
}

fn assert_terminal_restore_order(output: &[u8]) -> Result<()> {
    let enter_alt = first_escape(output, b"\x1b[?1049h")?;
    let mouse_on = first_escape(output, b"\x1b[?1000h")?;
    let paste_on = first_escape(output, b"\x1b[?2004h")?;
    let hide_cursor = first_escape(output, b"\x1b[?25l")?;
    let paste_off = last_escape(output, b"\x1b[?2004l")?;
    let mouse_off = last_escape(output, b"\x1b[?1000l")?;
    let leave_alt = last_escape(output, b"\x1b[?1049l")?;
    let show_cursor = last_escape(output, b"\x1b[?25h")?;
    ensure!(
        enter_alt < mouse_on && mouse_on < paste_on && paste_on < hide_cursor,
        "terminal setup escapes out of order"
    );
    ensure!(
        paste_off < mouse_off && mouse_off < leave_alt && leave_alt < show_cursor,
        "terminal restore escapes out of order"
    );
    Ok(())
}

#[test]
fn tui_pty_prompt_steer_palette_and_terminal_restore() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let temp = tempdir()?;
    let gate = temp.path().join("gate");
    let mut pty = Pty::spawn(&sandbox, &thread, &[], 120, 36)?;
    pty.wait_output(b"\x1b[?1049h", Duration::from_secs(10))?;
    pty.wait_output(b"1/1 online", Duration::from_secs(10))?;
    pty.wait_output(b"Type a message", Duration::from_secs(10))?;

    pty.send(b"hello from pty\r")?;
    pty.wait_output(b"echo: hello from pty", Duration::from_secs(10))?;
    wait_thread_idle(&sandbox, &thread)?;

    let steer = format!("steer-tool {}\r", gate.display());
    pty.send(steer.as_bytes())?;
    let marker = gate.with_extension("tool_open");
    wait_file(&marker, Duration::from_secs(10))?;
    pty.wait_output(b"Steer tool", Duration::from_secs(10))?;
    pty.send(b"steered from pty\r")?;
    pty.wait_output(b"Steering", Duration::from_secs(10))?;
    fs::write(&gate, "go")?;
    pty.wait_output(b"echo: steered from pty", Duration::from_secs(15))?;

    pty.send(&[0x10])?;
    pty.wait_output(b"Command palette", Duration::from_secs(10))?;
    pty.send(&[0x11])?;
    let status = pty.wait_exit(Duration::from_secs(10))?;
    ensure!(
        status.success(),
        "tui exit {status}; output:\n{}",
        String::from_utf8_lossy(pty.output())
    );
    ensure!(
        pty.termios_restored()?,
        "terminal attributes were not restored"
    );
    assert_terminal_restore_order(pty.output())?;
    ensure!(
        !String::from_utf8_lossy(pty.output()).contains("panicked"),
        "tui panicked:\n{}",
        String::from_utf8_lossy(pty.output())
    );
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one resize-during-editor PTY scenario reads in order"
)]
fn tui_pty_resize_while_editor_active_redraws_and_restores() -> Result<()> {
    let sandbox = Sandbox::start()?;
    let work = sandbox.work_str();
    let thread = sandbox.launch(&work)?;
    let temp = tempdir()?;
    let script: PathBuf = temp.path().join("editor.sh");
    let marker = temp.path().join("editor-active");
    let gate = temp.path().join("editor-exit");
    fs::write(
        &script,
        "#!/bin/sh\n\
         marker=$1\n\
         gate=$2\n\
         shift 2\n\
         file=$1\n\
         printf active > \"$marker\"\n\
         while [ ! -f \"$gate\" ]; do sleep 0.02; done\n\
         printf 'edited after resize\\nsecond line' > \"$file\"\n",
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let visual = format!(
        "{} {} {}",
        script.display(),
        marker.display(),
        gate.display()
    );
    let mut pty = Pty::spawn(&sandbox, &thread, &[("VISUAL", visual.as_str())], 100, 30)?;
    pty.wait_output(b"\x1b[?1049h", Duration::from_secs(10))?;
    pty.wait_output(b"Type a message", Duration::from_secs(10))?;
    pty.send(b"draft before resize")?;
    wait_draft(&sandbox.draft_path(), "draft before resize")?;

    pty.send(&[0x07])?;
    wait_file(&marker, Duration::from_secs(10))?;
    pty.wait_output(b"\x1b[?1049l", Duration::from_secs(10))?;
    pty.resize(150, 42)?;
    thread::sleep(Duration::from_millis(100));
    let before_resume = pty.output().len();
    fs::write(&gate, "go")?;
    pty.wait_output(b"edited after resize", Duration::from_secs(10))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pty.drain()?;
        let resumed = &pty.output()[before_resume..];
        if resumed
            .windows(b"\x1b[?1049h".len())
            .any(|window| window == b"\x1b[?1049h")
            && max_dash_run(resumed) > 120
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out waiting for resized redraw; resumed output:\n{}",
                String::from_utf8_lossy(resumed)
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
    pty.send(&[0x10])?;
    pty.wait_output(b"Command palette", Duration::from_secs(10))?;
    pty.send(&[0x11])?;
    let status = pty.wait_exit(Duration::from_secs(10))?;
    ensure!(
        status.success(),
        "tui exit {status}; output:\n{}",
        String::from_utf8_lossy(pty.output())
    );
    ensure!(
        pty.termios_restored()?,
        "terminal attributes were not restored"
    );
    assert_terminal_restore_order(pty.output())?;
    ensure!(
        count_escapes(pty.output(), b"\x1b[?1049h") >= 2,
        "editor handoff did not re-enter the alternate screen"
    );
    ensure!(
        count_escapes(pty.output(), b"\x1b[?2004h") >= 2,
        "editor handoff did not re-enable bracketed paste"
    );
    Ok(())
}
