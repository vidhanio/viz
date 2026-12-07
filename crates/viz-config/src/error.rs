//! Errors from locating, reading and deserializing configuration.

use std::{
    io,
    ops::Range,
    path::{Path, PathBuf},
};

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
    #[error("reading {path}")]
    Read {
        /// The file or directory being read.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// A config file could not be deserialized.
    #[error(
        "parsing {path}{location}: {message}",
        location = Error::format_location(*line, *column)
    )]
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

impl Error {
    /// Builds a [`Error::Parse`] for malformed TOML, locating the error in
    /// `text` when the parser reports a span.
    pub(crate) fn parse(path: &Path, text: &str, source: &toml::de::Error) -> Self {
        let (line, column) = Self::line_column(text, source.span());
        Self::Parse {
            path: path.to_path_buf(),
            line,
            column,
            message: "invalid TOML".to_owned(),
        }
    }

    /// Formats an optional line and column for the parse diagnostic.
    fn format_location(line: Option<usize>, column: Option<usize>) -> String {
        match (line, column) {
            (Some(line), Some(column)) => format!(" (line {line}, column {column})"),
            (Some(line), None) => format!(" (line {line})"),
            _ => String::new(),
        }
    }

    /// Converts a byte span into 1-based line and column numbers.
    fn line_column(text: &str, span: Option<Range<usize>>) -> (Option<usize>, Option<usize>) {
        let Some(span) = span else {
            return (None, None);
        };
        let mut offset = span.start.min(text.len());
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let prefix = &text[..offset];
        let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
        let col_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
        let column = prefix[col_start..].chars().count() + 1;
        (Some(line), Some(column))
    }
}

/// A `Result` with this crate's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
