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

/// Environment variable that opts debug builds into the live channel.
pub const LIVE_ENV: &str = "VIZ_LIVE";

/// Environment variable set to `"1"` to opt a debug build into inherited
/// `VIZ_CONFIG`/`VIZ_THREAD` overrides (used by `viz-dev shell` and
/// server-spawned harnesses).
pub const DEV_SANDBOX_ENV: &str = "VIZ_DEV_SANDBOX";

/// The default location channel for config, state, and runtime paths.
///
/// Debug builds isolate by default under `$XDG_STATE_HOME/viz-dev/dev` so a
/// `cargo run` binary can never reach the live daemon or `~/.local/state/viz`.
/// Set `VIZ_LIVE=1` to opt a debug build back into the live channel; release
/// builds always use [`Channel::Live`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Installed per-user locations (`$XDG_CONFIG_HOME/viz`, ...).
    Live,
    /// Isolated development locations under `$XDG_STATE_HOME/viz-dev/dev`.
    Dev,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildProfile {
    Debug,
    Release,
}

impl BuildProfile {
    const fn current() -> Self {
        if cfg!(debug_assertions) {
            Self::Debug
        } else {
            Self::Release
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveRequested {
    Yes,
    No,
}

impl Channel {
    /// The channel selected by this build and process environment.
    #[must_use]
    pub fn current() -> Self {
        let live = if live_requested() {
            LiveRequested::Yes
        } else {
            LiveRequested::No
        };
        Self::select(BuildProfile::current(), live)
    }

    const fn select(profile: BuildProfile, live: LiveRequested) -> Self {
        match (profile, live) {
            (BuildProfile::Debug, LiveRequested::No) => Self::Dev,
            (
                BuildProfile::Debug | BuildProfile::Release,
                LiveRequested::Yes | LiveRequested::No,
            ) => Self::Live,
        }
    }

    /// Whether this build and environment honor inherited `VIZ_CONFIG` and
    /// `VIZ_THREAD` variables.
    ///
    /// Debug builds ignore both unless `VIZ_LIVE=1` or `VIZ_DEV_SANDBOX=1`
    /// explicitly opts in; release builds always honor them. Explicit
    /// `--config` paths are unaffected.
    #[must_use]
    pub fn honors_inherited_env() -> bool {
        !cfg!(debug_assertions) || live_requested() || dev_sandbox_requested()
    }

    /// Resolves this channel's config directory.
    ///
    /// # Errors
    /// Returns [`Error::NoHome`] if the XDG fallback cannot be located.
    pub fn config_dir(self) -> Result<PathBuf> {
        match self {
            Self::Live => Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("viz")),
            Self::Dev => Ok(dev_root()?.join("dev")),
        }
    }

    /// Resolves this channel's default state directory.
    ///
    /// # Errors
    /// Returns [`Error::NoHome`] if the XDG fallback cannot be located.
    pub fn state_dir(self) -> Result<PathBuf> {
        match self {
            Self::Live => state_dir(),
            Self::Dev => Ok(dev_root()?.join("dev").join("state")),
        }
    }

    /// Resolves this channel's runtime directory, falling back to the
    /// channel's state/config location when no login runtime directory exists.
    #[must_use]
    pub fn runtime_dir(self) -> Option<PathBuf> {
        match self {
            Self::Live => login_runtime_dir()
                .map(|dir| dir.join("viz"))
                .or_else(|| self.state_dir().ok()),
            Self::Dev => login_runtime_dir()
                .map(|dir| dir.join("viz-dev"))
                .or_else(|| dev_root().ok().map(|dir| dir.join("dev"))),
        }
    }

    /// Resolves this channel's default local Unix socket path.
    ///
    /// # Errors
    /// Returns [`Error::NoHome`] if the fallback directory cannot be located,
    /// or [`Error::InvalidSocket`] if the resolved path exceeds platform
    /// socket limits.
    pub fn default_socket(self) -> Result<SocketPath> {
        let path = match (self, login_runtime_dir()) {
            (Self::Live, Some(runtime)) => live_runtime_socket(&runtime),
            (Self::Live, None) => live_state_socket(&self.state_dir()?),
            (Self::Dev, Some(runtime)) => dev_runtime_socket(&runtime),
            (Self::Dev, None) => dev_state_socket(&dev_root()?),
        };
        SocketPath::new(path)
    }

    /// Resolves this channel's default config file path.
    ///
    /// # Errors
    /// Returns [`Error::NoHome`] if the config directory cannot be located.
    pub fn config_path(self) -> Result<PathBuf> {
        Ok(self.config_dir()?.join("config.toml"))
    }
}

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

    /// The resolved config directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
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
        directory
            .map_or_else(|| Channel::current().state_dir(), Ok)
            .map(Self)
    }

    /// The resolved state directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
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

/// Names under [`StateRoot`] reserved for shared state, never environment
/// directories.
const RESERVED_STATE_DIRS: &[&str] = &["worktrees", "bots", "probe", "client", "logs"];

/// Returns the reserved state sibling name matching `name`, if any.
pub fn reserved_state_name(name: &str) -> Option<&'static str> {
    RESERVED_STATE_DIRS
        .iter()
        .copied()
        .find(|reserved| *reserved == name)
}

/// Locates viz's per-user runtime directory (`$XDG_RUNTIME_DIR/viz`, or
/// `/run/user/<uid>/viz` on Linux), falling back to the state directory.
/// Debug builds use the isolated `viz-dev` channel unless `VIZ_LIVE=1`.
#[must_use]
pub fn runtime_dir() -> Option<PathBuf> {
    Channel::current().runtime_dir()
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

fn dev_root() -> Result<PathBuf> {
    Ok(xdg("XDG_STATE_HOME", ".local/state")?.join("viz-dev"))
}

fn live_runtime_socket(runtime: &Path) -> PathBuf {
    runtime.join("viz").join("rpc.sock")
}

fn live_state_socket(state_dir: &Path) -> PathBuf {
    state_dir.join("rpc.sock")
}

fn dev_runtime_socket(runtime: &Path) -> PathBuf {
    runtime.join("viz-dev").join("dev.sock")
}

fn dev_state_socket(dev_root: &Path) -> PathBuf {
    dev_root.join("dev").join("rpc.sock")
}

fn env_is_one(key: &str) -> bool {
    env::var_os(key).is_some_and(|value| value == "1")
}

fn live_requested() -> bool {
    env_is_one(LIVE_ENV)
}

fn dev_sandbox_requested() -> bool {
    env_is_one(DEV_SANDBOX_ENV)
}

/// Resolves the default local Unix domain socket path shared by server,
/// desktop, and CLI:
///
/// Uses the login runtime directory when available and falls back to the state
/// directory. Debug builds use the isolated `viz-dev` channel unless
/// `VIZ_LIVE=1`.
///
/// # Errors
///
/// Returns [`Error::NoHome`] if the fallback state directory cannot be located,
/// or [`Error::InvalidSocket`] if the resolved path exceeds platform socket
/// path limits.
pub fn default_socket() -> Result<SocketPath> {
    Channel::current().default_socket()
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
        let trailing = bytes.ends_with(b"/") || bytes.ends_with(b"/.");
        let reason = if !path.is_absolute() {
            "socket path must be absolute"
        } else if path.file_name().is_none() || trailing {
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        BuildProfile, Channel, LiveRequested, dev_runtime_socket, dev_state_socket,
        live_runtime_socket, live_state_socket,
    };

    #[test]
    fn debug_builds_select_dev_unless_live_is_requested() {
        assert_eq!(
            Channel::select(BuildProfile::Debug, LiveRequested::No),
            Channel::Dev
        );
        assert_eq!(
            Channel::select(BuildProfile::Debug, LiveRequested::Yes),
            Channel::Live
        );
        assert_eq!(
            Channel::select(BuildProfile::Release, LiveRequested::No),
            Channel::Live
        );
        assert_eq!(
            Channel::select(BuildProfile::Release, LiveRequested::Yes),
            Channel::Live
        );
    }

    #[test]
    fn channel_sockets_use_runtime_dir_or_channel_fallback() {
        let dev_root = Path::new("/state/viz-dev");
        let state = Path::new("/state/viz");
        assert_eq!(
            dev_state_socket(dev_root),
            Path::new("/state/viz-dev/dev/rpc.sock")
        );
        assert_eq!(
            dev_runtime_socket(Path::new("/run/user/1000")),
            Path::new("/run/user/1000/viz-dev/dev.sock")
        );
        assert_eq!(live_state_socket(state), Path::new("/state/viz/rpc.sock"));
        assert_eq!(
            live_runtime_socket(Path::new("/run/user/1000")),
            Path::new("/run/user/1000/viz/rpc.sock")
        );
    }
}
