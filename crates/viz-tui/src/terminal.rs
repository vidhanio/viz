use std::{env, fs, io, process::Command};

use crossterm::{
    cursor::{Hide, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};

pub struct TerminalGuard {
    kitty: bool,
}
impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        let guard = Self {
            kitty: terminal::supports_keyboard_enhancement().unwrap_or(false),
        };
        guard.resume_after_editor()?;
        Ok(guard)
    }

    fn resume_after_editor(&self) -> io::Result<()> {
        terminal::enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            Hide
        )?;
        if self.kitty {
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        Ok(())
    }

    fn suspend_for_editor(&self) -> io::Result<()> {
        if self.kitty {
            let _pop = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
        let restore = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        terminal::disable_raw_mode()?;
        restore
    }

    pub fn edit(&self, text: &str) -> io::Result<io::Result<String>> {
        let file = match tempfile::Builder::new().suffix(".md").tempfile() {
            Ok(file) => file,
            Err(error) => return Ok(Err(error)),
        };
        self.suspend_for_editor()?;
        let result = (|| {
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
                .status()?;
            if !status.success() {
                return Err(io::Error::other(status.to_string()));
            }
            fs::read_to_string(file.path())
        })();
        self.resume_after_editor()?;
        Ok(result)
    }
}
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _restore = self.suspend_for_editor();
    }
}
