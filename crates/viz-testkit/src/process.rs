//! Process liveness and lifecycle signaling for sandbox daemons.

use std::{
    io, thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};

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

#[expect(
    unsafe_code,
    reason = "libc::kill delivers lifecycle signals to sandbox daemons"
)]
pub fn send_signal(pid: i32, signal: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pid must be positive",
        ));
    }
    // SAFETY: pid is a positive process id and signal is a valid libc constant.
    let result = unsafe { libc::kill(pid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Gracefully stops a detached process by PID: `SIGTERM`, bounded wait, then
/// `SIGKILL` fallback.
///
/// # Errors
/// Returns an error if the PID cannot be signalled or the process survives
/// `SIGKILL`.
pub fn stop_process(pid: u32, grace: Duration) -> Result<()> {
    if !process_alive(pid) {
        return Ok(());
    }
    let pid_i32 = i32::try_from(pid).context("process id out of range")?;
    let _ignored = send_signal(pid_i32, libc::SIGTERM);
    let deadline = Instant::now() + grace;
    while process_alive(pid) {
        if Instant::now() >= deadline {
            let _ignored = send_signal(pid_i32, libc::SIGKILL);
            let kill_deadline = Instant::now() + Duration::from_secs(2);
            while process_alive(pid) && Instant::now() < kill_deadline {
                thread::sleep(Duration::from_millis(25));
            }
            if process_alive(pid) {
                bail!("process {pid} did not exit after SIGKILL");
            }
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}
