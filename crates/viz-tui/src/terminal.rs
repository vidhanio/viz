use std::{io, sync::OnceLock};

use crossterm::{
    cursor::{Hide, Show},
    event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};

fn restore_terminal() -> io::Result<()> {
    let mut first = None;
    let mut record = |result: io::Result<()>| {
        if let Err(error) = result {
            first.get_or_insert(error);
        }
    };
    let mut stdout = io::stdout();
    record(disable_raw_mode());
    record(execute!(stdout, DisableBracketedPaste));
    record(execute!(stdout, DisableMouseCapture));
    record(execute!(stdout, LeaveAlternateScreen));
    record(execute!(stdout, Show));
    first.map_or(Ok(()), Err)
}

fn enter_terminal() -> io::Result<()> {
    enable_raw_mode()?;
    let result = execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        Hide
    );
    if let Err(error) = result {
        let _ignored = restore_terminal();
        return Err(error);
    }
    Ok(())
}

fn install_panic_hook() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    if INSTALLED.set(()).is_err() {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ignored = restore_terminal();
        previous(info);
    }));
}

pub fn suspend() -> io::Result<()> {
    restore_terminal()
}

pub fn resume() -> io::Result<()> {
    enter_terminal()
}

#[derive(Debug)]
pub struct Guard;
impl Guard {
    pub fn enter() -> io::Result<Self> {
        enter_terminal()?;
        install_panic_hook();
        Ok(Self)
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        let _ignored = restore_terminal();
    }
}
