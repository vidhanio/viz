//! Errors from locating, reading and deserializing configuration.

use std::{io, path::PathBuf};

/// Errors from locating, reading or deserializing configuration.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Neither `$HOME` nor the relevant XDG variable is set.
    #[error("cannot locate {var}: set $HOME or ${var}")]
    NoHome {
        /// The XDG variable that was needed, e.g. `XDG_STATE_HOME`.
        var: &'static str,
    },
    /// A Unix socket path is relative, missing a parent, or exceeds OS limits.
    #[error("invalid Unix socket path {path}: {reason}")]
    InvalidSocket {
        /// The rejected socket path.
        path: PathBuf,
        /// Why the path cannot be bound or connected to.
        reason: &'static str,
    },
    /// A config file could not be read.
    #[error("reading {path}: {source}")]
    Read {
        /// The file or directory being read.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// A config file could not be deserialized.
    #[error("parsing {path}{location}: {message}", location = format_location(*line, *column))]
    Parse {
        /// The file being parsed.
        path: PathBuf,
        /// 1-based line number, when available.
        line: Option<usize>,
        /// 1-based column number, when available.
        column: Option<usize>,
        /// Diagnostic derived from the error category and settings table.
        message: String,
    },
}

fn format_location(line: Option<usize>, column: Option<usize>) -> String {
    match (line, column) {
        (Some(line), Some(column)) => format!(" (line {line}, column {column})"),
        (Some(line), None) => format!(" (line {line})"),
        _ => String::new(),
    }
}

/// A `Result` with this crate's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
