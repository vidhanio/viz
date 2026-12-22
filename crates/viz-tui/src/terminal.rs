//! RAII terminal guard with explicit ownership and editor handoff.

use std::{
    env, fs, io,
    io::{IsTerminal as _, Write as _},
    sync::OnceLock,
    thread::ThreadId,
};

use crossterm::{
    cursor::{Hide, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use tokio::process::Command;

use crate::probe::ProbePlan;

trait Ops: std::fmt::Debug + Send {
    fn enable_raw_mode(&mut self) -> io::Result<()>;
    fn disable_raw_mode(&mut self) -> io::Result<()>;
    fn enter_alternate_screen(&mut self) -> io::Result<()>;
    fn leave_alternate_screen(&mut self) -> io::Result<()>;
    fn enable_mouse(&mut self) -> io::Result<()>;
    fn disable_mouse(&mut self) -> io::Result<()>;
    fn enable_paste(&mut self) -> io::Result<()>;
    fn disable_paste(&mut self) -> io::Result<()>;
    fn hide_cursor(&mut self) -> io::Result<()>;
    fn show_cursor(&mut self) -> io::Result<()>;
    fn push_kitty(&mut self) -> io::Result<()>;
    fn pop_kitty(&mut self) -> io::Result<()>;
}

#[derive(Debug)]
struct RealOps;

impl Ops for RealOps {
    fn enable_raw_mode(&mut self) -> io::Result<()> {
        terminal::enable_raw_mode()
    }

    fn disable_raw_mode(&mut self) -> io::Result<()> {
        terminal::disable_raw_mode()
    }

    fn enter_alternate_screen(&mut self) -> io::Result<()> {
        execute!(io::stdout(), EnterAlternateScreen)
    }

    fn leave_alternate_screen(&mut self) -> io::Result<()> {
        execute!(io::stdout(), LeaveAlternateScreen)
    }

    fn enable_mouse(&mut self) -> io::Result<()> {
        execute!(io::stdout(), EnableMouseCapture)
    }

    fn disable_mouse(&mut self) -> io::Result<()> {
        execute!(io::stdout(), DisableMouseCapture)
    }

    fn enable_paste(&mut self) -> io::Result<()> {
        execute!(io::stdout(), EnableBracketedPaste)
    }

    fn disable_paste(&mut self) -> io::Result<()> {
        execute!(io::stdout(), DisableBracketedPaste)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        execute!(io::stdout(), Hide)
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        execute!(io::stdout(), Show)
    }

    fn push_kitty(&mut self) -> io::Result<()> {
        execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
    }

    fn pop_kitty(&mut self) -> io::Result<()> {
        execute!(io::stdout(), PopKeyboardEnhancementFlags)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    Active,
    Suspended,
}

#[derive(Debug)]
pub struct TerminalGuard {
    ops: Box<dyn Ops>,
    kitty: bool,
    kitty_active: bool,
    state: Ownership,
}

impl TerminalGuard {
    pub fn enter(probe: ProbePlan) -> io::Result<Self> {
        let kitty = probe.allows_queries()
            && io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && matches!(terminal::supports_keyboard_enhancement(), Ok(true));
        let mut guard = Self::with_ops(Box::new(RealOps), kitty);
        guard.resume()?;
        install_panic_hook();
        Ok(guard)
    }

    fn with_ops(ops: Box<dyn Ops>, kitty: bool) -> Self {
        Self {
            ops,
            kitty,
            kitty_active: false,
            state: Ownership::Suspended,
        }
    }

    /// Leaves fullscreen/raw mode, best-effort across every mode. Idempotent
    /// and only pops Kitty keyboard enhancement flags that were actually
    /// pushed.
    pub fn suspend(&mut self) -> io::Result<()> {
        if self.state == Ownership::Suspended {
            return Ok(());
        }
        self.restore()
    }

    /// Re-enters fullscreen/raw mode. Idempotent; a failed resume rolls back
    /// any partially entered state without popping unpushed Kitty flags.
    pub fn resume(&mut self) -> io::Result<()> {
        if self.state == Ownership::Active {
            return Ok(());
        }
        if let Err(error) = self.attempt_enter() {
            let _ignored = self.restore();
            return Err(error);
        }
        self.state = Ownership::Active;
        Ok(())
    }

    fn attempt_enter(&mut self) -> io::Result<()> {
        self.ops.enable_raw_mode()?;
        self.ops.enter_alternate_screen()?;
        self.ops.enable_mouse()?;
        self.ops.enable_paste()?;
        self.ops.hide_cursor()?;
        if self.kitty {
            self.ops.push_kitty()?;
            self.kitty_active = true;
        }
        Ok(())
    }

    fn restore(&mut self) -> io::Result<()> {
        self.state = Ownership::Suspended;
        let mut first = None;
        let mut record = |result: io::Result<()>| {
            if let Err(error) = result {
                first.get_or_insert(error);
            }
        };
        if self.kitty_active {
            self.kitty_active = false;
            record(self.ops.pop_kitty());
        }
        record(self.ops.disable_paste());
        record(self.ops.disable_mouse());
        record(self.ops.leave_alternate_screen());
        record(self.ops.show_cursor());
        record(self.ops.disable_raw_mode());
        first.map_or(Ok(()), Err)
    }

    pub async fn edit_async(&mut self, text: &str) -> io::Result<io::Result<String>> {
        let file = match tempfile::Builder::new().suffix(".md").tempfile() {
            Ok(file) => file,
            Err(error) => return Ok(Err(error)),
        };
        self.suspend()?;
        let result = async {
            fs::write(file.path(), text)?;
            let command = ["VISUAL", "EDITOR"]
                .into_iter()
                .filter_map(|name| env::var(name).ok())
                .find(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "vi".into());
            let args = shlex::split(&command).ok_or_else(|| io::Error::other("invalid command"))?;
            let (program, arguments) = args
                .split_first()
                .ok_or_else(|| io::Error::other("missing editor"))?;
            let status = Command::new(program)
                .args(arguments)
                .arg(file.path())
                .status()
                .await?;
            if !status.success() {
                return Err(io::Error::other(status.to_string()));
            }
            fs::read_to_string(file.path())
        }
        .await;
        self.resume()?;
        Ok(result)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ignored = self.suspend();
    }
}

fn should_restore_terminal(ui_thread: Option<ThreadId>, current: ThreadId) -> bool {
    ui_thread == Some(current)
}

fn install_panic_hook() {
    static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();
    static INSTALLED: OnceLock<()> = OnceLock::new();
    let _recorded = UI_THREAD.set(std::thread::current().id());
    if INSTALLED.set(()).is_err() {
        return;
    }
    // The hook is best-effort because a panic may happen while an operation
    // is mid-write; terminal ownership flags live per guard instance.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if should_restore_terminal(UI_THREAD.get().copied(), std::thread::current().id()) {
            let _ignored = terminal::disable_raw_mode();
            let _ignored = execute!(
                io::stdout(),
                DisableBracketedPaste,
                DisableMouseCapture,
                LeaveAlternateScreen,
                Show
            );
            let mut stdout = io::stdout();
            let _ignored = stdout.write_all(b"\x1b[<u");
            let _ignored = stdout.flush();
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::disallowed_types,
        reason = "synchronous unit-test recorder with no awaits"
    )]

    use std::sync::{Arc, Mutex};

    use super::{Ops, Ownership, TerminalGuard, should_restore_terminal};

    #[derive(Debug, Clone)]
    struct FakeOps {
        calls: Arc<Mutex<Vec<&'static str>>>,
        fail: Arc<Mutex<Option<&'static str>>>,
    }

    impl FakeOps {
        fn record(&self, name: &'static str) -> std::io::Result<()> {
            let mut fail = self
                .fail
                .lock()
                .map_err(|_poisoned| std::io::Error::other("poisoned fail lock"))?;
            let failed = fail.is_some_and(|wanted| wanted == name);
            if failed {
                *fail = None;
            }
            drop(fail);
            self.calls
                .lock()
                .map_err(|_poisoned| std::io::Error::other("poisoned calls lock"))?
                .push(name);
            if failed {
                Err(std::io::Error::other(format!("failed {name}")))
            } else {
                Ok(())
            }
        }
    }

    impl Ops for FakeOps {
        fn enable_raw_mode(&mut self) -> std::io::Result<()> {
            self.record("enable_raw")
        }

        fn disable_raw_mode(&mut self) -> std::io::Result<()> {
            self.record("disable_raw")
        }

        fn enter_alternate_screen(&mut self) -> std::io::Result<()> {
            self.record("enter_screen")
        }

        fn leave_alternate_screen(&mut self) -> std::io::Result<()> {
            self.record("leave_screen")
        }

        fn enable_mouse(&mut self) -> std::io::Result<()> {
            self.record("enable_mouse")
        }

        fn disable_mouse(&mut self) -> std::io::Result<()> {
            self.record("disable_mouse")
        }

        fn enable_paste(&mut self) -> std::io::Result<()> {
            self.record("enable_paste")
        }

        fn disable_paste(&mut self) -> std::io::Result<()> {
            self.record("disable_paste")
        }

        fn hide_cursor(&mut self) -> std::io::Result<()> {
            self.record("hide_cursor")
        }

        fn show_cursor(&mut self) -> std::io::Result<()> {
            self.record("show_cursor")
        }

        fn push_kitty(&mut self) -> std::io::Result<()> {
            self.record("push_kitty")
        }

        fn pop_kitty(&mut self) -> std::io::Result<()> {
            self.record("pop_kitty")
        }
    }

    fn count(calls: &[&'static str], name: &str) -> usize {
        calls.iter().filter(|call| **call == name).count()
    }

    #[test]
    fn panic_hook_restores_terminal_only_on_ui_thread() {
        let ui = std::thread::current().id();
        let background = std::thread::spawn(|| std::thread::current().id())
            .join()
            .expect("join thread");
        assert!(should_restore_terminal(Some(ui), ui));
        assert!(!should_restore_terminal(Some(ui), background));
        assert!(!should_restore_terminal(None, ui));
    }

    #[test]
    fn failed_init_never_pops_unpushed_kitty_or_double_tears_down() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(Mutex::new(Some("push_kitty")));
        let mut guard = TerminalGuard::with_ops(
            Box::new(FakeOps {
                calls: Arc::clone(&calls),
                fail: Arc::clone(&fail),
            }),
            true,
        );
        assert!(guard.resume().is_err());
        assert_eq!(guard.state, Ownership::Suspended);
        assert!(!guard.kitty_active);
        let after_failure = calls.lock().expect("calls").clone();
        assert_eq!(count(&after_failure, "push_kitty"), 1);
        assert_eq!(count(&after_failure, "pop_kitty"), 0);
        assert_eq!(count(&after_failure, "disable_raw"), 1);
        drop(guard);
        assert_eq!(
            *calls.lock().expect("calls"),
            after_failure,
            "dropping a failed guard must not tear down twice"
        );
    }

    #[test]
    fn suspend_resume_and_drop_are_idempotent_with_failed_resume_rollback() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(Mutex::new(None));
        let mut guard = TerminalGuard::with_ops(
            Box::new(FakeOps {
                calls: Arc::clone(&calls),
                fail: Arc::clone(&fail),
            }),
            true,
        );
        guard.resume().expect("enter");
        guard.resume().expect("already active is a no-op");
        assert_eq!(count(&calls.lock().expect("calls"), "enable_raw"), 1);
        guard.suspend().expect("suspend");
        guard.suspend().expect("already suspended is a no-op");
        let after_suspend = calls.lock().expect("calls").clone();
        assert_eq!(count(&after_suspend, "pop_kitty"), 1);

        *fail.lock().expect("fail") = Some("push_kitty");
        assert!(guard.resume().is_err());
        assert_eq!(guard.state, Ownership::Suspended);
        assert!(!guard.kitty_active);
        let after_failed_resume = calls.lock().expect("calls").clone();
        assert_eq!(count(&after_failed_resume, "pop_kitty"), 1);
        assert!(count(&after_failed_resume, "leave_screen") >= 2);

        guard.resume().expect("retry succeeds");
        assert_eq!(guard.state, Ownership::Active);
        drop(guard);
        let final_calls = calls.lock().expect("calls").clone();
        assert_eq!(count(&final_calls, "push_kitty"), 3);
        assert_eq!(count(&final_calls, "pop_kitty"), 2);
    }
}
