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

/// Immutable files beside the selected config file. Keep paths private so
/// callers only receive contents, even when Home Manager installs symlinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRoot(PathBuf);

impl ConfigRoot {
    /// # Errors
    /// Returns an error if the config file cannot be located.
    pub fn resolve(explicit: Option<&Path>) -> Result<Self> {
        let mut path = crate::config_path(explicit)?;
        path.pop();
        Ok(Self(path))
    }

    /// # Errors
    /// Returns errors reading an existing owner profile.
    pub fn profile(&self) -> std::io::Result<Option<String>> {
        match std::fs::read_to_string(self.0.join("USER.md")) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn asset(&self, directory: &str, name: &str) -> std::io::Result<PathBuf> {
        if Path::new(name).file_name() != Some(name.as_ref()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("expected a filename in {directory}/, got {name:?}"),
            ));
        }
        Ok(self.0.join(directory).join(name))
    }

    /// # Errors
    /// Returns errors locating or reading the avatar.
    pub fn avatar(&self, name: &str) -> std::io::Result<Vec<u8>> {
        std::fs::read(self.asset("avatars", name)?)
    }

    /// # Errors
    /// Returns errors locating or reading the base instructions.
    pub fn instructions(&self, name: &str) -> std::io::Result<String> {
        std::fs::read_to_string(self.asset("bots", name)?)
    }
}

/// Writable storage shared by local clients and environments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRoot(PathBuf);

impl StateRoot {
    /// # Errors
    /// Returns errors resolving the XDG fallback.
    pub fn new(directory: Option<PathBuf>) -> Result<Self> {
        directory.map_or_else(state_dir, Ok).map(Self)
    }

    /// # Errors
    /// Returns configuration or state directory resolution errors.
    pub fn load(config: Option<&Path>) -> Result<Self> {
        #[derive(Default, serde::Deserialize)]
        struct Storage {
            state_dir: Option<PathBuf>,
        }
        Self::new(crate::Component::Server.load::<Storage>(config)?.state_dir)
    }

    #[must_use]
    pub fn client(&self) -> PathBuf {
        self.0.join("client")
    }

    /// # Errors
    /// Returns errors creating the shared log directory.
    pub fn logs(&self) -> std::io::Result<PathBuf> {
        let dir = self.0.join("logs");
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[must_use]
    pub fn environment(&self, name: &str) -> PathBuf {
        self.0.join(name)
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
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "PathBuf")]
pub struct SocketPath(String);

impl TryFrom<PathBuf> for SocketPath {
    type Error = Error;

    fn try_from(path: PathBuf) -> Result<Self> {
        Self::new(path)
    }
}

impl SocketPath {
    pub(crate) fn tailscaled() -> Self {
        Self("/var/run/tailscale/tailscaled.sock".into())
    }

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
