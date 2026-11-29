//! Locating and loading viz's single TOML configuration file.
//!
//! Every component reads the same file and deserializes only its own top-level
//! table (`[server]`, `[desktop]`). Clients also read the shared
//! `[client]` table. The file location is, in order: an
//! explicit `--config` path, the component's environment variable
//! (`$VIZ_SERVER_CONFIG`, `$VIZ_DESKTOP_CONFIG`, `$VIZ_CLI_CONFIG`), then
//! `$XDG_CONFIG_HOME/viz/config.toml` (default `~/.config/viz/config.toml`).
//! A missing default file or missing table yields defaults; an explicit
//! `--config` or `$VIZ_*_CONFIG` path that does not exist returns an error.

use std::{
    fs,
    io::{self, Read as _},
    ops::Range,
    path::{Path, PathBuf},
};

use serde::de::DeserializeOwned;

use crate::{
    Client, Error, Result,
    paths::{config_dir, var},
};

/// A viz program that reads its own table of the shared config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    /// `viz-server`, table `[server]`.
    Server,
    /// `viz-desktop`, table `[desktop]`.
    Desktop,
    /// The `viz` command, which has no table of its own.
    Cli,
}

enum ConfigPath {
    Explicit(PathBuf),
    Default(PathBuf),
}

impl ConfigPath {
    fn as_path(&self) -> &Path {
        match self {
            Self::Explicit(path) | Self::Default(path) => path,
        }
    }

    fn into_path(self) -> PathBuf {
        match self {
            Self::Explicit(path) | Self::Default(path) => path,
        }
    }
}

impl Component {
    /// The top-level table this component reads, or `None` when it has none of
    /// its own.
    #[must_use]
    pub const fn table(self) -> Option<&'static str> {
        match self {
            Self::Server => Some("server"),
            Self::Desktop => Some("desktop"),
            Self::Cli => None,
        }
    }

    /// The environment variable that overrides the config file path.
    #[must_use]
    pub const fn env_var(self) -> &'static str {
        match self {
            Self::Server => "VIZ_SERVER_CONFIG",
            Self::Desktop => "VIZ_DESKTOP_CONFIG",
            Self::Cli => "VIZ_CLI_CONFIG",
        }
    }

    /// Resolves the config file path without opening it.
    ///
    /// # Errors
    /// Returns an error if the default config directory cannot be located.
    pub fn path(self, explicit: Option<&Path>) -> Result<PathBuf> {
        self.resolve_path(explicit).map(ConfigPath::into_path)
    }

    /// Loads this component's table, returning defaults if the default file or
    /// the table does not exist.
    ///
    /// # Errors
    /// Returns an error if the location cannot be resolved, if an explicit or
    /// environment-configured file does not exist, or if the file cannot be
    /// read or deserialized.
    pub fn load<T: DeserializeOwned + Default>(self, explicit: Option<&Path>) -> Result<T> {
        let config_path = self.resolve_path(explicit)?;
        let mut file = read(&config_path)?;
        self.table().map_or_else(
            || Ok(T::default()),
            |table| take(&mut file, table, config_path.as_path()),
        )
    }

    /// Loads only the shared `[client]` table.
    ///
    /// # Errors
    /// As [`Component::load`].
    pub fn client(self, explicit: Option<&Path>) -> Result<Client> {
        let config_path = self.resolve_path(explicit)?;
        take(&mut read(&config_path)?, "client", config_path.as_path())
    }

    /// Loads the shared `[client]` table together with this component's own
    /// table, for programs that connect to a server.
    ///
    /// # Errors
    /// As [`Component::load`].
    pub fn load_client<T: DeserializeOwned + Default>(
        self,
        explicit: Option<&Path>,
    ) -> Result<(Client, T)> {
        let config_path = self.resolve_path(explicit)?;
        let mut file = read(&config_path)?;
        let path = config_path.as_path();
        let client = take(&mut file, "client", path)?;
        let own = self
            .table()
            .map_or_else(|| Ok(T::default()), |table| take(&mut file, table, path))?;
        Ok((client, own))
    }

    fn resolve_path(self, explicit: Option<&Path>) -> Result<ConfigPath> {
        if let Some(path) = explicit {
            return Ok(ConfigPath::Explicit(path.to_path_buf()));
        }
        match var(self.env_var()) {
            Some(path) => Ok(ConfigPath::Explicit(path)),
            None => Ok(ConfigPath::Default(config_dir()?.join("config.toml"))),
        }
    }
}

fn read(config_path: &ConfigPath) -> Result<toml::Table> {
    let path = config_path.as_path();
    let text = match read_regular(path) {
        Ok(text) => text,
        Err(source)
            if source.kind() == io::ErrorKind::NotFound
                && matches!(config_path, ConfigPath::Default(_)) =>
        {
            return Ok(toml::Table::new());
        }
        Err(source) => {
            return Err(Error::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    toml::from_str(&text).map_err(|source| parse_error(path, &text, &source))
}

fn read_regular(path: &Path) -> io::Result<String> {
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{Mode, OFlags, open};
        fs::File::from(open(
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    };
    #[cfg(not(unix))]
    let mut file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "config must be a regular file",
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

fn take<T: DeserializeOwned + Default>(
    file: &mut toml::Table,
    key: &str,
    path: &Path,
) -> Result<T> {
    file.remove(key).map_or_else(
        || Ok(T::default()),
        |table| {
            table.try_into().map_err(|_| Error::Parse {
                path: path.to_path_buf(),
                line: None,
                column: None,
                message: format!("invalid [{key}] settings"),
            })
        },
    )
}

fn parse_error(path: &Path, text: &str, source: &toml::de::Error) -> Error {
    let (line, column) = line_column(text, source.span());
    Error::Parse {
        path: path.to_path_buf(),
        line,
        column,
        message: "invalid TOML".to_owned(),
    }
}

fn line_column(text: &str, span: Option<Range<usize>>) -> (Option<usize>, Option<usize>) {
    let Some(span) = span else {
        return (None, None);
    };
    let mut offset = span.start.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let prefix = &text[..offset];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let column = prefix[col_start..].chars().count() + 1;
    (Some(line), Some(column))
}
