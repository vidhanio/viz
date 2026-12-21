//! Process liveness, ownership verification, signaling, and termination guards.

use std::{
    fmt, fs, io,
    path::Path,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};

/// The current process's user id.
#[must_use]
#[expect(
    unsafe_code,
    reason = "libc::getuid is the only portable way to read the effective uid without a dependency"
)]
pub fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and does not mutate state.
    unsafe { libc::getuid() }
}

/// Returns whether `pid` currently exists.
#[must_use]
#[expect(
    unsafe_code,
    reason = "libc::kill(pid, 0) is the portable existence probe"
)]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) only probes process existence for a positive pid.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Reads a process's start time from `/proc/<pid>/stat` field 22.
#[cfg(target_os = "linux")]
#[must_use]
pub fn process_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_start_time(&stat)
}

/// Reads a process's start time (unsupported outside Linux).
#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

fn parse_start_time(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn cmdline_has_arg(pid: u32, expected: &Path) -> bool {
    let Ok(bytes) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let expected = expected.as_os_str().as_encoded_bytes();
    bytes
        .split(|byte| *byte == 0)
        .any(|argument| argument == expected)
}

#[cfg(not(target_os = "linux"))]
fn cmdline_has_arg(_pid: u32, _expected: &Path) -> bool {
    false
}

/// Identity of a detached sandbox daemon: PID plus `/proc/<pid>/stat` start
/// time, verified against the daemon's config path before signaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pid: u32,
    start_time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    Owned,
    Exited,
    Mismatch,
}

impl ProcessIdentity {
    /// Captures `pid` and its process start time.
    ///
    /// # Errors
    /// Returns an error if `pid` is zero or its start time cannot be read.
    pub fn capture(pid: u32) -> Result<Self> {
        ensure!(pid > 0, "process id must be positive");
        let start_time = process_start_time(pid)
            .with_context(|| format!("read start time for process {pid}"))?;
        Ok(Self { pid, start_time })
    }

    /// The process id.
    #[must_use]
    pub const fn pid(self) -> u32 {
        self.pid
    }

    /// The `/proc/<pid>/stat` start time.
    #[must_use]
    pub const fn start_time(self) -> u64 {
        self.start_time
    }

    /// Whether `pid` still exists with the recorded start time.
    #[must_use]
    pub fn is_alive(self) -> bool {
        process_start_time(self.pid) == Some(self.start_time)
    }

    /// Whether `pid` still has the recorded start time and its command line
    /// references `config_path`.
    #[must_use]
    pub fn matches_config(self, config_path: &Path) -> bool {
        self.ownership(config_path) == Ownership::Owned
    }

    fn ownership(self, config_path: &Path) -> Ownership {
        match process_start_time(self.pid) {
            None => Ownership::Exited,
            Some(start_time) if start_time != self.start_time => Ownership::Mismatch,
            Some(_) if !cmdline_has_arg(self.pid, config_path) => Ownership::Mismatch,
            Some(_) => Ownership::Owned,
        }
    }

    /// Writes `pid` and start time as two lines to `path`.
    ///
    /// # Errors
    /// Returns an error if the file cannot be written.
    pub fn write(self, path: &Path) -> Result<()> {
        fs::write(path, format!("{}\n{}\n", self.pid, self.start_time))
            .with_context(|| format!("write process metadata {}", path.display()))
    }

    /// Reads process metadata from `path`, returning `Ok(None)` when absent.
    ///
    /// # Errors
    /// Returns an error if the file is unreadable or malformed.
    pub fn read(path: &Path) -> Result<Option<Self>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read process metadata {}", path.display()));
            }
        };
        let mut lines = text.lines();
        let pid: u32 = lines
            .next()
            .and_then(|line| line.trim().parse().ok())
            .with_context(|| format!("parse PID from {}", path.display()))?;
        let start_time: u64 = lines
            .next()
            .and_then(|line| line.trim().parse().ok())
            .with_context(|| format!("parse start time from {}", path.display()))?;
        ensure!(
            pid > 0,
            "process metadata {} contains zero PID",
            path.display()
        );
        Ok(Some(Self { pid, start_time }))
    }
}

/// Returns whether the process group `pgid` still has any member.
#[must_use]
#[expect(
    unsafe_code,
    reason = "libc::kill(-pgid, 0) is the portable process group existence probe"
)]
pub fn group_alive(pgid: u32) -> bool {
    let Some(target) = i32::try_from(pgid)
        .ok()
        .filter(|id| *id > 0)
        .and_then(i32::checked_neg)
    else {
        return false;
    };
    // SAFETY: a negative pid probes the process group led by `pgid`.
    let result = unsafe { libc::kill(target, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Signals delivered to sandbox daemon process groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminationSignal {
    /// `SIGINT`.
    Interrupt,
    /// `SIGTERM`.
    Terminate,
}

impl TerminationSignal {
    const fn libc_signal(self) -> i32 {
        match self {
            Self::Interrupt => libc::SIGINT,
            Self::Terminate => libc::SIGTERM,
        }
    }
}

#[expect(
    unsafe_code,
    reason = "libc::kill delivers lifecycle signals to sandbox daemon process groups"
)]
pub fn send_group_signal(pgid: u32, signal: i32) -> io::Result<()> {
    let pgid = i32::try_from(pgid)
        .ok()
        .filter(|id| *id > 0)
        .and_then(i32::checked_neg)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid process group id"))?;
    // SAFETY: a negative pid addresses the process group led by `pgid`.
    let result = unsafe { libc::kill(pgid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Sends `signal` to a single child process.
///
/// # Errors
/// Returns an error if `pid` is invalid or signaling fails.
#[expect(
    unsafe_code,
    reason = "libc::kill forwards termination signals to ephemeral child processes"
)]
pub fn signal_process(pid: u32, signal: TerminationSignal) -> Result<()> {
    let pid = i32::try_from(pid).context("process id out of range")?;
    ensure!(pid > 0, "process id must be positive");
    // SAFETY: pid is a positive process id and signal is SIGINT/SIGTERM.
    let result = unsafe { libc::kill(pid, signal.libc_signal()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error()).context("signal child process")
    }
}

/// Stops a detached process group only if `identity` still matches
/// `config_path` (start time and config path in `/proc/<pid>/cmdline`).
///
/// Sends `SIGTERM` to the process group, waits up to `grace`, then verifies
/// again before falling back to `SIGKILL`. A reused or unrelated PID is never
/// signaled.
///
/// # Errors
/// Returns an error if the process group survives `SIGKILL`.
pub fn stop_process(identity: ProcessIdentity, config_path: &Path, grace: Duration) -> Result<()> {
    if identity.ownership(config_path) != Ownership::Owned {
        return Ok(());
    }
    let _ignored = send_group_signal(identity.pid, libc::SIGTERM);
    let deadline = Instant::now() + grace;
    let mut confirmed_exit = false;
    loop {
        match identity.ownership(config_path) {
            Ownership::Owned => {
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Ownership::Exited => {
                confirmed_exit = true;
                break;
            }
            Ownership::Mismatch => break,
        }
    }
    if identity.ownership(config_path) == Ownership::Owned {
        // Re-verified owned immediately before escalating to SIGKILL.
        let _ignored = send_group_signal(identity.pid, libc::SIGKILL);
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        while identity.ownership(config_path) == Ownership::Owned && Instant::now() < kill_deadline
        {
            thread::sleep(Duration::from_millis(25));
        }
        match identity.ownership(config_path) {
            Ownership::Owned => {
                bail!("process group {} did not exit after SIGKILL", identity.pid);
            }
            Ownership::Exited => confirmed_exit = true,
            Ownership::Mismatch => {}
        }
    }
    if confirmed_exit {
        // Best-effort group kill so descendants in the confirmed owned
        // daemon's process group do not linger after the leader exits.
        let _ignored = send_group_signal(identity.pid, libc::SIGKILL);
    }
    Ok(())
}

static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
static TERMINATE_SEEN: AtomicBool = AtomicBool::new(false);

extern "C" fn record_interrupt(_signal: libc::c_int) {
    let _ignored = INTERRUPTS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn record_terminate(_signal: libc::c_int) {
    TERMINATE_SEEN.store(true, Ordering::SeqCst);
}

/// RAII guard that catches `SIGINT` and `SIGTERM` so ephemeral sessions can
/// forward them and await child exit before cleanup.
pub struct SignalGuard {
    old_interrupt: libc::sighandler_t,
    old_terminate: libc::sighandler_t,
}

impl fmt::Debug for SignalGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SignalGuard")
    }
}

impl SignalGuard {
    /// Installs handlers for `SIGINT` and `SIGTERM`.
    ///
    /// # Errors
    /// Returns an error if a signal handler cannot be installed.
    #[expect(
        unsafe_code,
        reason = "libc::signal installs async-signal-safe cleanup handlers"
    )]
    pub fn install() -> Result<Self> {
        INTERRUPTS.store(0, Ordering::SeqCst);
        TERMINATE_SEEN.store(false, Ordering::SeqCst);
        let interrupt_handler = record_interrupt as *const () as libc::sighandler_t;
        let terminate_handler = record_terminate as *const () as libc::sighandler_t;
        // SAFETY: handlers only update atomics and libc::signal is the
        // standard installation call.
        let old_interrupt = unsafe { libc::signal(libc::SIGINT, interrupt_handler) };
        if old_interrupt == libc::SIG_ERR {
            return Err(io::Error::last_os_error()).context("install SIGINT handler");
        }
        // SAFETY: handler only updates an atomic and libc::signal is the
        // standard installation call.
        let old_terminate = unsafe { libc::signal(libc::SIGTERM, terminate_handler) };
        if old_terminate == libc::SIG_ERR {
            // SAFETY: restore the previously saved SIGINT handler.
            let _ignored = unsafe { libc::signal(libc::SIGINT, old_interrupt) };
            return Err(io::Error::last_os_error()).context("install SIGTERM handler");
        }
        Ok(Self {
            old_interrupt,
            old_terminate,
        })
    }

    /// Returns and clears the number of `SIGINT` signals received.
    #[must_use]
    pub fn take_interrupts(&self) -> u32 {
        INTERRUPTS.swap(0, Ordering::SeqCst)
    }

    /// Returns and clears whether `SIGTERM` was received.
    #[must_use]
    pub fn take_terminate(&self) -> bool {
        TERMINATE_SEEN.swap(false, Ordering::SeqCst)
    }
}

impl Drop for SignalGuard {
    #[expect(
        unsafe_code,
        reason = "restoring saved signal handlers requires libc::signal"
    )]
    fn drop(&mut self) {
        // SAFETY: restoring handlers saved by `install`.
        unsafe {
            let _ignored = libc::signal(libc::SIGINT, self.old_interrupt);
            let _ignored = libc::signal(libc::SIGTERM, self.old_terminate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_start_time;

    #[test]
    fn parses_start_time_from_proc_stat_with_parentheses_in_comm() {
        let mut fields = vec!["S"; 19];
        fields.push("424242");
        fields.push("0");
        let stat = format!("123 (weird) name) {} 0 0 0", fields.join(" "));
        assert_eq!(parse_start_time(&stat), Some(424_242));
    }
}
