//! Locating and loading viz's single TOML configuration file.
//!
//! Every component reads the same file and deserializes only its own top-level
//! table (`[server]`, `[desktop]`). Clients also read the shared
//! `[client]` table. The file location is, in order: an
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
    Client, Error, Result,
    paths::{config_dir, var},
};

/// The environment variable that overrides the config file path.
pub const CONFIG_ENV: &str = "VIZ_CONFIG";

/// A part of viz that reads its own table of the shared config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    /// `viz server`, table `[server]`.
    Server,
    /// `viz desktop`, table `[desktop]`.
    Desktop,
    /// The terminal client and one-shot commands, which have no table of
    /// their own.
    Cli,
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
        self.table().map_or_else(
            || Ok(T::default()),
            |table| config_path.take(&mut file, table),
        )
    }

    /// Loads only the shared `[client]` table.
    ///
    /// # Errors
    /// As [`Component::load`].
    pub fn client(self, explicit: Option<&Path>) -> Result<Client> {
        let config_path = ConfigPath::resolve(explicit)?;
        let mut file = config_path.read()?;
        config_path.take(&mut file, "client")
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
        let config_path = ConfigPath::resolve(explicit)?;
        let mut file = config_path.read()?;
        let client = config_path.take(&mut file, "client")?;
        let own = self.table().map_or_else(
            || Ok(T::default()),
            |table| config_path.take(&mut file, table),
        )?;
        Ok((client, own))
    }
}

/// Resolves the config file path without opening it.
///
/// # Errors
/// Returns an error if the default config directory cannot be located.
pub fn config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    ConfigPath::resolve(explicit).map(ConfigPath::into_path)
}
