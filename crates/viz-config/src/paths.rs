//! Where viz keeps its config, state, and default local Unix socket.

use std::{
    env,
    path::{Path, PathBuf},
};

use crate::{Error, Result};

/// Maximum encoded byte length of a Unix domain socket path excluding the NUL
/// terminator (`103` on BSD/macOS, `107` on Linux).
pub const MAX_UNIX_SOCKET_PATH: usize = if cfg!(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
)) {
    103
} else {
    107
};

/// Filesystem locations viz uses, following the XDG base directory spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// `$XDG_CONFIG_HOME/viz`.
    pub config_dir: PathBuf,
    /// `$STATE_DIRECTORY` (systemd `StateDirectory=`), default
    /// `$XDG_STATE_HOME/viz`: databases and logs.
    pub state_dir: PathBuf,
    /// `$XDG_DATA_HOME/viz`: files the user owns and edits, such as bots.
    pub data_dir: PathBuf,
}

impl Paths {
    /// Client and server databases share the configured state directory.
    ///
    /// # Errors
    /// Returns configuration or state directory resolution errors.
    pub fn client_state_dir(config: Option<&Path>) -> Result<PathBuf> {
        #[derive(Default, serde::Deserialize)]
        struct Storage {
            state_dir: Option<PathBuf>,
        }
        crate::Component::Server
            .load::<Storage>(config)?
            .state_dir
            .map_or_else(state_dir, Ok)
    }

    /// Resolves paths from the process environment. Empty variables count as
    /// unset.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoHome`] if a needed XDG variable and `$HOME` are both
    /// unset.
    pub fn from_env() -> Result<Self> {
        let config_dir = config_dir()?;
        let state_dir = state_dir()?;
        let data_dir = xdg("XDG_DATA_HOME", ".local/share")?.join("viz");
        Ok(Self {
            config_dir,
            state_dir,
            data_dir,
        })
    }
}

/// Locates viz's per-user runtime directory (`$XDG_RUNTIME_DIR/viz`, or
/// `/run/user/<uid>/viz` on Linux), falling back to the state directory.
#[must_use]
pub fn runtime_dir() -> Option<PathBuf> {
    login_runtime_dir()
        .map(|dir| dir.join("viz"))
        .or_else(|| state_dir().ok())
}

fn login_runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = var("XDG_RUNTIME_DIR").filter(|dir| dir.is_absolute()) {
        return Some(dir);
    }
    #[cfg(target_os = "linux")]
    {
        let dir = PathBuf::from("/run/user").join(rustix::process::getuid().as_raw().to_string());
        if dir.is_dir() {
            return Some(dir);
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(dir) = var("TMPDIR").filter(|dir| dir.is_absolute()) {
        return Some(dir);
    }
    None
}

fn state_dir() -> Result<PathBuf> {
    match var("STATE_DIRECTORY") {
        Some(dir) => Ok(dir),
        None => Ok(xdg("XDG_STATE_HOME", ".local/state")?.join("viz")),
    }
}

/// Resolves the default local Unix domain socket path shared by server,
/// desktop, and CLI:
///
/// Uses the login runtime directory when available and falls back to the state
/// directory.
///
/// # Errors
///
/// Returns [`Error::NoHome`] if the fallback state directory cannot be located,
/// or [`Error::InvalidSocket`] if the resolved path exceeds platform socket
/// path limits.
pub fn default_socket() -> Result<SocketPath> {
    let path = login_runtime_dir().map_or_else(
        || state_dir().map(|dir| dir.join("rpc.sock")),
        |dir| Ok(dir.join("viz").join("rpc.sock")),
    )?;
    SocketPath::new(path)
}

/// A path a Unix socket can be bound at: absolute, naming a file in a
/// directory, UTF-8 (it travels in environment variables and config), with
/// no NUL, and within the platform's address limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketPath(String);

impl SocketPath {
    /// # Errors
    ///
    /// Returns [`Error::InvalidSocket`] if `path` is not a valid Unix socket
    /// path.
    pub fn new(path: PathBuf) -> Result<Self> {
        let bytes = path.as_os_str().as_encoded_bytes();
        let (too_long, nul) = (bytes.len() > MAX_UNIX_SOCKET_PATH, bytes.contains(&0));
        let reason = if !path.is_absolute() {
            "socket path must be absolute"
        } else if path.file_name().is_none() {
            "socket path must name a file inside a directory"
        } else if too_long {
            "socket path exceeds platform sockaddr_un length limit"
        } else if nul {
            "socket path must not contain NUL bytes"
        } else {
            return match path.into_os_string().into_string() {
                Ok(text) => Ok(Self(text)),
                Err(path) => Err(Error::InvalidSocket {
                    path: path.into(),
                    reason: "socket path must be UTF-8",
                }),
            };
        };
        Err(Error::InvalidSocket { path, reason })
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The directory the socket lives in.
    #[must_use]
    pub fn directory(&self) -> PathBuf {
        // A path naming a file pops to its directory.
        let mut directory = PathBuf::from(&self.0);
        directory.pop();
        directory
    }
}

impl AsRef<Path> for SocketPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

pub fn config_dir() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("viz"))
}

pub fn var(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn xdg(key: &'static str, fallback: &str) -> Result<PathBuf> {
    var(key)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            var("HOME")
                .filter(|home| home.is_absolute())
                .map(|home| home.join(fallback))
        })
        .ok_or(Error::NoHome { var: key })
}
