//! Named and ephemeral isolated sandboxes for `just dev`.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt,
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::{
        fs::{DirBuilderExt as _, PermissionsExt as _},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use viz_config::MAX_UNIX_SOCKET_PATH;
use viz_testkit::{
    DaemonProcess, HarnessConfig, ProcessIdentity, SandboxConfig, SandboxDir, current_uid,
    echo_harness, stop_process,
};

use crate::real::load_real_harnesses;

const PEER_LIMIT: usize = 32;
const STOP_GRACE: Duration = Duration::from_secs(5);

/// A validated sandbox name safe to use as a directory component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxName(String);

impl SandboxName {
    /// Parses and validates a sandbox name.
    ///
    /// # Errors
    /// Returns an error unless the name is 1-48 ASCII letters, digits, `-`,
    /// or `_`, starting with an ASCII letter or digit.
    pub fn parse(value: &str) -> Result<Self> {
        ensure!(!value.is_empty(), "sandbox name must not be empty");
        ensure!(
            value.len() <= 48,
            "sandbox name must be at most 48 characters"
        );
        ensure!(
            value
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric()),
            "sandbox name must start with an ASCII letter or digit"
        );
        ensure!(
            value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "sandbox name may only contain ASCII letters, digits, '-' and '_'"
        );
        Ok(Self(value.to_owned()))
    }

    /// The validated name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SandboxName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Outcome of [`Sandbox::up`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpOutcome {
    /// Daemons were started.
    Started,
    /// The named sandbox was already running and was reused.
    AlreadyRunning,
}

/// One peer daemon directory inside a sandbox.
#[derive(Debug)]
pub struct Peer {
    name: String,
    dir: SandboxDir,
}

impl Peer {
    /// Peer environment name, e.g. `peer1`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Peer sandbox directory.
    #[must_use]
    pub const fn dir(&self) -> &SandboxDir {
        &self.dir
    }

    /// Peer PID file.
    #[must_use]
    pub fn pid_path(&self) -> PathBuf {
        self.dir.path().join("server.pid")
    }

    /// Peer `server.log`.
    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.dir.log_path()
    }

    /// Peer `config.toml`.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.dir.config_path()
    }
}

/// A sandbox directory and its configuration.
#[derive(Debug)]
pub struct Sandbox {
    name: SandboxName,
    dir: SandboxDir,
}

impl Sandbox {
    /// Resolves the on-disk path for a named sandbox.
    ///
    /// Long names (or long runtime directories) that would push a peer socket
    /// over [`MAX_UNIX_SOCKET_PATH`] fall back to a stable short-hash path.
    #[must_use]
    pub fn named_path(name: &SandboxName) -> PathBuf {
        let hash = short_hash(name.as_str());
        let runtime_base =
            absolute_env_path("XDG_RUNTIME_DIR").map(|runtime| runtime.join("viz-dev"));
        let normal = runtime_base.as_ref().map_or_else(
            || PathBuf::from("/tmp").join(format!("viz-dev-{}-{}", current_uid(), name.as_str())),
            |base| base.join(name.as_str()),
        );
        if root_fits(&normal) {
            return normal;
        }
        if let Some(base) = &runtime_base {
            let short = base.join(format!("s-{hash}"));
            if root_fits(&short) {
                return short;
            }
        }
        let tmp_short = PathBuf::from("/tmp").join(format!("viz-dev-{}-{hash}", current_uid()));
        if root_fits(&tmp_short) {
            return tmp_short;
        }
        PathBuf::from("/tmp").join(format!("v-{hash}"))
    }

    /// Whether a named sandbox directory exists.
    #[must_use]
    pub fn exists(name: &SandboxName) -> bool {
        Self::named_path(name).is_dir()
    }

    /// Creates or opens a named private sandbox directory.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created or its socket path
    /// exceeds the platform limit.
    pub fn create(name: SandboxName) -> Result<Self> {
        let path = Self::named_path(&name);
        if let Some(parent) = path.parent()
            && parent.file_name().is_some_and(|name| name == "viz-dev")
        {
            ensure_private_dir(parent)?;
        }
        let dir = SandboxDir::named(path)?;
        Ok(Self { name, dir })
    }

    /// Opens an existing named sandbox.
    ///
    /// # Errors
    /// Returns an error if the sandbox does not exist or is invalid.
    pub fn open(name: SandboxName) -> Result<Self> {
        let path = Self::named_path(&name);
        if !path.is_dir() {
            bail!("sandbox {name} does not exist; run `just dev up --name {name}` first");
        }
        let dir = SandboxDir::named(path)?;
        Ok(Self { name, dir })
    }

    /// Creates an ephemeral private sandbox directory removed on drop.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created or its socket path
    /// exceeds the platform limit.
    pub fn ephemeral(name: SandboxName) -> Result<Self> {
        let hash = short_hash(name.as_str());
        let normal_prefix = format!("ephemeral-{}-", name.as_str());
        let short_prefix = format!("e-{hash}-");
        let dir = if let Some(runtime) = absolute_env_path("XDG_RUNTIME_DIR") {
            let base = runtime.join("viz-dev");
            if ephemeral_socket_fits(&base, &normal_prefix) {
                ensure_private_dir(&base)?;
                SandboxDir::ephemeral_in(&base, &normal_prefix)?
            } else if ephemeral_socket_fits(&base, &short_prefix) {
                ensure_private_dir(&base)?;
                SandboxDir::ephemeral_in(&base, &short_prefix)?
            } else {
                ephemeral_in_tmp(&hash)?
            }
        } else {
            ephemeral_in_tmp(&hash)?
        };
        Ok(Self { name, dir })
    }

    /// The sandbox name.
    #[must_use]
    pub const fn name(&self) -> &SandboxName {
        &self.name
    }

    /// The sandbox directory.
    #[must_use]
    pub const fn dir(&self) -> &SandboxDir {
        &self.dir
    }

    /// Path to the main `config.toml`.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.dir.config_path()
    }

    /// Path to the main daemon's socket.
    ///
    /// # Errors
    /// Returns an error if the socket path exceeds the platform limit.
    pub fn socket_path(&self) -> Result<PathBuf> {
        self.dir.default_socket()
    }

    /// Path to the main daemon's `server.log`.
    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.dir.log_path()
    }

    /// Path to the main daemon's PID file.
    #[must_use]
    pub fn pid_path(&self) -> PathBuf {
        self.dir.path().join("server.pid")
    }

    /// Reads the recorded main daemon identity, if any.
    ///
    /// # Errors
    /// Returns an error if the metadata file is unreadable or malformed.
    pub fn main_identity(&self) -> Result<Option<ProcessIdentity>> {
        ProcessIdentity::read(&self.pid_path())
    }

    /// Whether the main daemon is owned by this sandbox and accepting socket
    /// connections.
    ///
    /// # Errors
    /// Returns an error if the metadata or socket path cannot be resolved.
    pub fn is_running(&self) -> Result<bool> {
        let Some(identity) = self.main_identity()? else {
            return Ok(false);
        };
        if !identity.matches_config(&self.config_path()) {
            return Ok(false);
        }
        Ok(UnixStream::connect(self.socket_path()?).is_ok())
    }

    /// Existing peer directories, sorted by peer index.
    ///
    /// # Errors
    /// Returns an error if the peers directory cannot be read.
    pub fn existing_peers(&self) -> Result<Vec<Peer>> {
        let peers_dir = self.peers_dir();
        let entries = match fs::read_dir(&peers_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read peers directory {}", peers_dir.display()));
            }
        };
        let mut peers = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", peers_dir.display()))?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_peer_name(&name) {
                continue;
            }
            let dir = SandboxDir::named(path)?;
            peers.push(Peer { name, dir });
        }
        peers.sort_by_key(|peer| peer_index(&peer.name));
        Ok(peers)
    }

    /// Creates or reuses a named sandbox and starts its daemon(s).
    ///
    /// # Errors
    /// Returns an error if configuration, spawning, or readiness fails.
    pub fn up(&self, peers: usize, real: bool) -> Result<UpOutcome> {
        validate_peers(peers)?;
        if self.is_running()? {
            return Ok(UpOutcome::AlreadyRunning);
        }
        self.stop_all()?;
        let started = self.start_daemons(peers, real)?;
        let identities = started
            .daemons
            .iter()
            .map(|daemon| {
                let pid = daemon.pid().context("daemon pid")?;
                ProcessIdentity::capture(pid)
            })
            .collect::<Result<Vec<_>>>()?;
        for (peer, identity) in started.peers.iter().zip(identities.iter()) {
            identity.write(&peer.pid_path())?;
        }
        identities
            .last()
            .context("main daemon identity")?
            .write(&self.pid_path())?;
        for daemon in started.daemons {
            let _identity = daemon.detach()?;
        }
        Ok(UpOutcome::Started)
    }

    /// Starts daemons for an ephemeral session, returning child handles.
    ///
    /// # Errors
    /// Returns an error if configuration or spawning fails.
    pub fn start_ephemeral(&self, peers: usize, real: bool) -> Result<Vec<DaemonProcess>> {
        validate_peers(peers)?;
        let started = self.start_daemons(peers, real)?;
        Ok(started.daemons)
    }

    /// Stops the main daemon and all peer daemons, removing stale PID files
    /// and sockets while leaving config and state on disk.
    ///
    /// # Errors
    /// Returns an error if any daemon cannot be stopped or files cannot be
    /// cleaned up.
    pub fn stop_all(&self) -> Result<()> {
        let mut targets = Vec::new();
        if let Some(identity) = self.main_identity()? {
            targets.push(StopTarget {
                identity,
                pid_path: self.pid_path(),
                socket_path: self.socket_path().ok(),
                config_path: self.config_path(),
            });
        }
        for peer in self.existing_peers()? {
            if let Some(identity) = ProcessIdentity::read(&peer.pid_path())? {
                targets.push(StopTarget {
                    identity,
                    pid_path: peer.pid_path(),
                    socket_path: peer.dir().default_socket().ok(),
                    config_path: peer.config_path(),
                });
            }
        }
        let mut first_error = None;
        for target in targets {
            match stop_process(target.identity, &target.config_path, STOP_GRACE) {
                Ok(()) => {
                    remove_if_exists(&target.pid_path)?;
                    if let Some(socket_path) = target.socket_path {
                        remove_if_exists(&socket_path)?;
                    }
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    /// Stops daemons and deletes the sandbox directory.
    ///
    /// # Errors
    /// Returns an error if stopping or deletion fails.
    pub fn reset(&self) -> Result<()> {
        self.stop_all()?;
        self.dir.remove()?;
        self.remove_empty_base();
        Ok(())
    }

    pub(crate) fn remove_empty_base(&self) {
        if let Some(runtime) = absolute_env_path("XDG_RUNTIME_DIR") {
            let base = runtime.join("viz-dev");
            if self.dir.path().parent() == Some(base.as_path()) {
                let _ignored = fs::remove_dir(&base);
            }
        }
    }

    fn peers_dir(&self) -> PathBuf {
        self.dir.path().join("peers")
    }

    fn start_daemons(&self, peers: usize, real: bool) -> Result<StartedDaemons> {
        let prepared = self.write_configs(peers, real)?;
        let binary = viz_binary()?;
        let mut daemons = Vec::new();
        for peer in &prepared.peers {
            daemons.push(DaemonProcess::spawn_with_env(
                &binary,
                peer.dir(),
                &prepared.forwarded_env,
            )?);
        }
        daemons.push(DaemonProcess::spawn_with_env(
            &binary,
            &self.dir,
            &prepared.forwarded_env,
        )?);
        Ok(StartedDaemons {
            peers: prepared.peers,
            daemons,
        })
    }

    fn write_configs(&self, peers: usize, real: bool) -> Result<PreparedConfigs> {
        let real_harnesses = load_real_harnesses(real)?;
        let desired: Vec<String> = (1..peers).map(|index| format!("peer{index}")).collect();
        let mut peer_dirs = Vec::new();
        for name in &desired {
            let dir = SandboxDir::named(self.peers_dir().join(name))?;
            peer_dirs.push(Peer {
                name: name.clone(),
                dir,
            });
        }
        let mut endpoints = Vec::new();
        for peer in &peer_dirs {
            let socket = peer.dir().default_socket()?;
            let config = build_config(peer.dir(), peer.name(), &real_harnesses.configs, &[])?;
            config.write(&peer.dir().config_path())?;
            endpoints.push((peer.name().to_owned(), socket));
        }
        let main_config = build_config(&self.dir, "dev", &real_harnesses.configs, &endpoints)?;
        main_config.write(&self.config_path())?;
        Ok(PreparedConfigs {
            peers: peer_dirs,
            forwarded_env: real_harnesses.forwarded_env,
        })
    }
}

/// A running ephemeral sandbox whose daemons and directory clean up on drop.
#[derive(Debug)]
pub struct EphemeralSession {
    sandbox: Sandbox,
    daemons: Vec<DaemonProcess>,
}

impl EphemeralSession {
    /// Wraps a sandbox and its running daemons.
    #[must_use]
    pub const fn new(sandbox: Sandbox, daemons: Vec<DaemonProcess>) -> Self {
        Self { sandbox, daemons }
    }

    /// Path to the ephemeral sandbox config.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.sandbox.config_path()
    }
}

impl Drop for EphemeralSession {
    fn drop(&mut self) {
        for daemon in &mut self.daemons {
            daemon.stop();
        }
        self.daemons.clear();
        let _ignored = self.sandbox.dir().remove();
        self.sandbox.remove_empty_base();
    }
}

/// Resolves the `viz` binary under test.
///
/// # Errors
/// Returns an error if neither `$VIZ_BIN` nor the sibling `viz` binary exists.
pub fn viz_binary() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("VIZ_BIN") {
        let path = PathBuf::from(path);
        ensure!(path.is_file(), "VIZ_BIN={} is not a file", path.display());
        return Ok(path);
    }
    let current = std::env::current_exe().context("locate viz-dev binary")?;
    let sibling = current.with_file_name("viz");
    ensure!(
        sibling.is_file(),
        "cannot locate the viz binary beside {}; run `cargo build --package viz` or set VIZ_BIN",
        current.display()
    );
    Ok(sibling)
}

struct PreparedConfigs {
    peers: Vec<Peer>,
    forwarded_env: BTreeMap<String, OsString>,
}

struct StartedDaemons {
    peers: Vec<Peer>,
    daemons: Vec<DaemonProcess>,
}

struct StopTarget {
    identity: ProcessIdentity,
    pid_path: PathBuf,
    socket_path: Option<PathBuf>,
    config_path: PathBuf,
}

fn validate_peers(peers: usize) -> Result<()> {
    ensure!(peers >= 1, "--peers must be at least 1");
    ensure!(peers <= PEER_LIMIT, "--peers must be at most {PEER_LIMIT}");
    Ok(())
}

fn build_config(
    dir: &SandboxDir,
    environment: &str,
    real_harnesses: &BTreeMap<String, HarnessConfig>,
    peers: &[(String, PathBuf)],
) -> Result<SandboxConfig> {
    let mut builder = SandboxConfig::builder(environment, dir).default_harness("echo");
    for (id, config) in real_harnesses {
        builder = builder.harness_config(id.clone(), config.clone());
    }
    builder = builder.harness(echo_harness("echo", "Echo fixture", &[]));
    for (name, socket) in peers {
        let endpoint = format!(
            "unix:{}",
            socket.to_str().context("peer socket path is not UTF-8")?
        );
        builder = builder.peer(name.clone(), endpoint);
    }
    Ok(builder.build())
}

fn absolute_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                bail!("{} is not a directory", path.display());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .with_context(|| format!("create directory {}", path.display()))?;
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspect directory {}", path.display()));
        }
    }
    fs::set_permissions(path, Permissions::from_mode(0o700))
        .with_context(|| format!("make directory private {}", path.display()))
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

fn is_peer_name(name: &str) -> bool {
    name.strip_prefix("peer").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn peer_index(name: &str) -> usize {
    name.strip_prefix("peer")
        .and_then(|suffix| suffix.parse().ok())
        .unwrap_or(usize::MAX)
}

fn short_hash(value: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn root_fits(root: &Path) -> bool {
    let socket = root
        .join("peers")
        .join(format!("peer{}", PEER_LIMIT - 1))
        .join("rpc.sock");
    socket.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH
}

fn ephemeral_socket_fits(parent: &Path, prefix: &str) -> bool {
    let socket = parent.join(format!("{prefix}xxxxxxxx")).join("rpc.sock");
    socket.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH
}

fn ephemeral_in_tmp(hash: &str) -> Result<SandboxDir> {
    let normal = format!("viz-dev-{}-{hash}-", current_uid());
    if ephemeral_socket_fits(Path::new("/tmp"), &normal) {
        return SandboxDir::ephemeral_in(Path::new("/tmp"), &normal);
    }
    SandboxDir::ephemeral_in(Path::new("/tmp"), &format!("v-{hash}-"))
}
