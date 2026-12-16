//! Locating and loading viz's single TOML configuration file.
//!
//! Every component reads the same file and deserializes only its own top-level
//! table: `[server]`, `[bots]`, or the shared `[client]` table. The file
//! location is, in order: an
//! explicit `--config` path, [`CONFIG_ENV`] (`$VIZ_CONFIG`), then
//! `$XDG_CONFIG_HOME/viz/config.toml` (default `~/.config/viz/config.toml`).
//! A missing default file or missing table yields defaults; an explicit
//! `--config` or `$VIZ_CONFIG` path that does not exist returns an error.

use std::{
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use serde::de::DeserializeOwned;

use crate::{
    Error, Result,
    paths::{config_dir, var},
};

/// The environment variable that overrides the config file path.
pub const CONFIG_ENV: &str = "VIZ_CONFIG";

/// A part of viz that reads its own table of the shared config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    /// `viz server`, table `[server]`.
    Server,
    /// The server’s bot declarations.
    Bots,
    /// Named daemon endpoints.
    Environments,
    /// The desktop app, the terminal client, and one-shot commands, which
    /// share the table `[client]`.
    Client,
}

enum ConfigPath {
    Explicit(PathBuf),
    Default(PathBuf),
}

impl ConfigPath {
    /// Resolves the file without opening it: explicit path, then
    /// [`CONFIG_ENV`], then the default under the config directory.
    ///
    /// # Errors
    /// Returns an error if the default config directory cannot be located.
    fn resolve(explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            return Ok(Self::Explicit(path.to_path_buf()));
        }
        match var(CONFIG_ENV) {
            Some(path) => Ok(Self::Explicit(path)),
            None => Ok(Self::Default(config_dir()?.join("config.toml"))),
        }
    }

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

    /// Reads and parses the file, yielding an empty table when a missing file
    /// is the default rather than explicit.
    fn read(&self) -> Result<toml::Table> {
        let text = match self.read_regular() {
            Ok(text) => text,
            Err(source)
                if source.kind() == io::ErrorKind::NotFound && matches!(self, Self::Default(_)) =>
            {
                return Ok(toml::Table::new());
            }
            Err(source) => {
                return Err(Error::Read {
                    path: self.as_path().to_path_buf(),
                    source,
                });
            }
        };
        toml::from_str(&text).map_err(|source| Error::parse(self.as_path(), &text, &source))
    }

    #[expect(
        clippy::verbose_file_reads,
        reason = "the config is read through the no-follow descriptor opened above"
    )]
    fn read_regular(&self) -> io::Result<String> {
        #[cfg(unix)]
        let mut file = {
            use rustix::fs::{Mode, OFlags, open};
            fs::File::from(open(
                self.as_path(),
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?)
        };
        #[cfg(not(unix))]
        let mut file = fs::File::open(self.as_path())?;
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

    /// Removes `key` from the parsed file and deserializes it, defaulting when
    /// the table is absent.
    fn take<T: DeserializeOwned + Default>(&self, file: &mut toml::Table, key: &str) -> Result<T> {
        file.remove(key).map_or_else(
            || Ok(T::default()),
            |table| {
                table.try_into().map_err(|error| Error::Parse {
                    path: self.as_path().to_path_buf(),
                    line: None,
                    column: None,
                    message: format!("invalid [{key}] settings: {error}"),
                })
            },
        )
    }
}

impl Component {
    /// The top-level table this component reads.
    #[must_use]
    pub const fn table(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Bots => "bots",
            Self::Environments => "environments",
            Self::Client => "client",
        }
    }

    /// Loads this component's table, returning defaults if the default file or
    /// the table does not exist.
    ///
    /// # Errors
    /// Returns an error if the location cannot be resolved, if an explicit or
    /// environment-configured file does not exist, or if the file cannot be
    /// read or deserialized.
    pub fn load<T: DeserializeOwned + Default>(self, explicit: Option<&Path>) -> Result<T> {
        let config_path = ConfigPath::resolve(explicit)?;
        let mut file = config_path.read()?;
        config_path.take(&mut file, self.table())
    }
}

/// Resolves the config file path without opening it.
///
/// # Errors
/// Returns an error if the default config directory cannot be located.
pub fn config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    ConfigPath::resolve(explicit).map(ConfigPath::into_path)
}

/// Loads the optional top-level `projects` list of pinned repository paths.
///
/// Pinned repositories are shown even when they have no threads. A leading
/// `~/` expands to `$HOME`. A missing default config file or missing key
/// yields an empty list.
///
/// # Errors
/// Returns an error if the file cannot be read or parsed, if `projects` is not
/// a list of strings, or if a leading `~/` cannot be expanded.
pub fn pinned_repos(explicit: Option<&Path>) -> Result<Vec<String>> {
    let config_path = ConfigPath::resolve(explicit)?;
    let mut file = config_path.read()?;
    let Some(value) = file.remove("projects") else {
        return Ok(Vec::new());
    };
    let paths: Vec<String> = value.try_into().map_err(|error| Error::Parse {
        path: config_path.as_path().to_path_buf(),
        line: None,
        column: None,
        message: format!("invalid projects settings: {error}"),
    })?;
    paths.into_iter().map(expand_home).collect()
}

fn expand_home(path: String) -> Result<String> {
    let Some(rest) = path.strip_prefix("~/") else {
        return Ok(path);
    };
    let home = var("HOME")
        .filter(|home| home.is_absolute())
        .ok_or(Error::NoHome { var: "HOME" })?;
    Ok(home.join(rest).to_string_lossy().into_owned())
}
