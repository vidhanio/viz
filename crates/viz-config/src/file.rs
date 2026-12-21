//! Locating and loading viz's single TOML configuration file.
//!
//! Every component reads the same file and deserializes only its own top-level
//! table: `[server]`, `[bots]`, or the shared `[client]` table. The file
//! location is, in order: an
//! explicit `--config` path, [`CONFIG_ENV`] (`$VIZ_CONFIG`, honored in debug
//! builds only when `VIZ_LIVE=1` or `VIZ_DEV_SANDBOX=1`), then the default
//! channel config path: `$XDG_CONFIG_HOME/viz/config.toml` in release builds,
//! or `$XDG_STATE_HOME/viz-dev/dev/config.toml` in debug builds unless
//! `VIZ_LIVE=1` (see [`crate::Channel`]). A missing default file or missing
//! table yields defaults; an explicit `--config` or honored `$VIZ_CONFIG`
//! path that does not exist returns an error.

use std::{
    fs,
    io::{self, Read as _},
    path::{Path, PathBuf},
};

use serde::de::DeserializeOwned;

use crate::{Channel, Error, Result, paths::var};

/// The environment variable that overrides the config file path.
pub const CONFIG_ENV: &str = "VIZ_CONFIG";

/// The environment variable naming the thread a harness process runs for.
/// The server sets it for every harness, so `viz` commands run by an agent
/// act as that thread by default.
pub const THREAD_ENV: &str = "VIZ_THREAD";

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

#[derive(Debug)]
enum ConfigPath {
    Explicit(PathBuf),
    Default(PathBuf),
}

impl ConfigPath {
    /// Resolves the file without opening it: explicit path, then honored
    /// [`CONFIG_ENV`], then the default under the config directory.
    ///
    /// # Errors
    /// Returns an error if the default config directory cannot be located.
    fn resolve(explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            return Ok(Self::Explicit(path.to_path_buf()));
        }
        if Channel::honors_inherited_env()
            && let Some(path) = var(CONFIG_ENV)
        {
            return Ok(Self::Explicit(path));
        }
        Ok(Self::Default(Channel::current().config_path()?))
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
}

/// One parsed configuration file, read once and shared by every component.
#[derive(Debug)]
pub struct ConfigFile {
    path: ConfigPath,
    table: toml::Table,
}

impl ConfigFile {
    /// Reads and parses the configuration file once.
    ///
    /// # Errors
    /// Returns an error if the location cannot be resolved, if an explicit or
    /// environment-configured file does not exist, or if the file cannot be
    /// read or parsed.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let config_path = ConfigPath::resolve(explicit)?;
        let table = config_path.read()?;
        Ok(Self {
            path: config_path,
            table,
        })
    }

    /// The file's path when `--config` or [`CONFIG_ENV`] chose it, rather
    /// than the default location.
    #[must_use]
    pub fn explicit_path(&self) -> Option<&Path> {
        match &self.path {
            ConfigPath::Explicit(path) => Some(path),
            ConfigPath::Default(_) => None,
        }
    }

    /// Removes and deserializes one component's table, defaulting when absent.
    ///
    /// # Errors
    /// Returns an error if the table cannot be deserialized.
    pub fn section<T: DeserializeOwned + Default>(&mut self, component: Component) -> Result<T> {
        let key = component.table();
        let Some(table) = self.table.remove(key) else {
            return Ok(T::default());
        };
        table.try_into().map_err(|error| Error::Parse {
            path: self.path.as_path().to_path_buf(),
            line: None,
            column: None,
            message: format!("invalid [{key}] settings: {error}"),
        })
    }

    /// Removes and deserializes the optional top-level `projects` list of
    /// pinned repository paths.
    ///
    /// # Errors
    /// Returns an error if `projects` is not a list of strings or if a leading
    /// `~/` cannot be expanded.
    pub fn pinned_repos(&mut self) -> Result<Vec<String>> {
        let Some(value) = self.table.remove("projects") else {
            return Ok(Vec::new());
        };
        let paths: Vec<String> = value.try_into().map_err(|error| Error::Parse {
            path: self.path.as_path().to_path_buf(),
            line: None,
            column: None,
            message: format!("invalid projects settings: {error}"),
        })?;
        paths.into_iter().map(expand_home).collect()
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
        ConfigFile::load(explicit)?.section(self)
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
    ConfigFile::load(explicit)?.pinned_repos()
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
