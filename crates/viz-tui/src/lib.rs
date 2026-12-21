//! Fullscreen alternate-screen terminal client for viz.
//!
//! The composer is a plain, non-modal `tui-textarea-2` text box using standard
//! editing keys (arrows, Home/End, Ctrl/Alt word motions, Backspace/Delete,
//! Shift+Enter or Alt+Enter for a newline, Enter to send, paste, undo/redo).
//! `Ctrl+G` suspends the interface and edits the current draft in
//! `$VISUAL`/`$EDITOR` (falling back to `vi`). Vim-style keys remain only for
//! navigation of threads, transcript, and dialogs.
mod commands;
mod composer;
mod drafts;
mod images;
mod markdown;
mod question;
mod runtime;
mod submission;
mod terminal;
mod text;
mod theme;
mod transcript;
mod ui;
pub use runtime::{TuiError, run, run_with};
