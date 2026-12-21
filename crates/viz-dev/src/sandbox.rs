//! Named and ephemeral isolated sandboxes for `just dev`.

use std::{
    collections::BTreeMap,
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
use viz_config::Channel;
use viz_testkit::{
    DaemonProcess, HarnessConfig, SandboxConfig, SandboxDir, current_uid, echo_harness,
    process_alive, stop_process,
};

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
}

/// A sandbox directory and its configuration.
#[derive(Debug)]
pub struct Sandbox {
    name: SandboxName,
    dir: SandboxDir,
}

impl Sandbox {
    /// Resolves the on-disk path for a named sandbox.
    #[must_use]
    pub fn named_path(name: &SandboxName) -> PathBuf {
        absolute_env_path("XDG_RUNTIME_DIR").map_or_else(
            || PathBuf::from("/tmp").join(format!("viz-dev-{}-{}", current_uid(), name.as_str())),
            |runtime| runtime.join("viz-dev").join(name.as_str()),
        )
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
        let dir = if let Some(runtime) = absolute_env_path("XDG_RUNTIME_DIR") {
            let base = runtime.join("viz-dev");
            ensure_private_dir(&base)?;
            SandboxDir::ephemeral_in(&base, &format!("ephemeral-{}-", name.as_str()))?
        } else {
            SandboxDir::ephemeral_in(Path::new("/tmp"), &format!("viz-dev-{}-", current_uid()))?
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

    /// Reads the recorded main daemon PID, if any.
    ///
    /// # Errors
    /// Returns an error if the PID file is unreadable or malformed.
    pub fn main_pid(&self) -> Result<Option<u32>> {
        read_pid(&self.pid_path())
    }

    /// Whether the main daemon is alive and accepting socket connections.
    ///
    /// # Errors
    /// Returns an error if the PID or socket path cannot be resolved.
    pub fn is_running(&self) -> Result<bool> {
        let Some(pid) = self.main_pid()? else {
            return Ok(false);
        };
        if !process_alive(pid) {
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
        let main_pid = started
            .daemons
            .last()
            .and_then(DaemonProcess::pid)
            .context("main daemon pid")?;
        for (peer, daemon) in started.peers.iter().zip(started.daemons.iter()) {
            let pid = daemon.pid().context("peer daemon pid")?;
            write_pid(&peer.pid_path(), pid)?;
        }
        write_pid(&self.pid_path(), main_pid)?;
        for daemon in started.daemons {
            let _pid = daemon.detach()?;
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
        if let Some(pid) = self.main_pid()? {
            targets.push(StopTarget {
                pid,
                pid_path: self.pid_path(),
                socket_path: self.socket_path().ok(),
            });
        }
        for peer in self.existing_peers()? {
            if let Some(pid) = read_pid(&peer.pid_path())? {
                targets.push(StopTarget {
                    pid,
                    pid_path: peer.pid_path(),
                    socket_path: peer.dir().default_socket().ok(),
                });
            }
        }
        let mut first_error = None;
        for target in targets {
            match stop_process(target.pid, STOP_GRACE) {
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
        let peer_dirs = self.write_configs(peers, real)?;
        let binary = viz_binary()?;
        let mut daemons = Vec::new();
        for peer in &peer_dirs {
            daemons.push(DaemonProcess::spawn(&binary, peer.dir())?);
        }
        daemons.push(DaemonProcess::spawn(&binary, &self.dir)?);
        Ok(StartedDaemons {
            peers: peer_dirs,
            daemons,
        })
    }

    fn write_configs(&self, peers: usize, real: bool) -> Result<Vec<Peer>> {
        let real_harnesses = if real {
            load_real_harnesses()?
        } else {
            BTreeMap::new()
        };
        let desired: Vec<String> = (1..peers).map(|index| format!("peer{index}")).collect();
        self.cleanup_extra_peers(&desired)?;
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
            let config = build_config(peer.dir(), peer.name(), &real_harnesses, &[])?;
            config.write(&peer.dir().config_path())?;
            endpoints.push((peer.name().to_owned(), socket));
        }
        let main_config = build_config(&self.dir, "dev", &real_harnesses, &endpoints)?;
        main_config.write(&self.config_path())?;
        Ok(peer_dirs)
    }

    fn cleanup_extra_peers(&self, desired: &[String]) -> Result<()> {
        let peers_dir = self.peers_dir();
        let entries = match fs::read_dir(&peers_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read peers directory {}", peers_dir.display()));
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", peers_dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if desired.iter().any(|wanted| wanted == &name) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(&path)
                    .with_context(|| format!("remove stale peer {}", path.display()))?;
            }
        }
        Ok(())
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

    /// Sandbox label for `$VIZ_DEV_SANDBOX`.
    #[must_use]
    pub fn label(&self) -> &str {
        self.sandbox.name().as_str()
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

/// Reads a PID file, returning `None` when it does not exist.
///
/// # Errors
/// Returns an error if the file is unreadable or malformed.
pub fn read_pid(path: &Path) -> Result<Option<u32>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read PID file {}", path.display()));
        }
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let pid: u32 = trimmed
        .parse()
        .with_context(|| format!("parse PID file {}", path.display()))?;
    ensure!(pid > 0, "PID file {} contains zero", path.display());
    Ok(Some(pid))
}

struct StartedDaemons {
    peers: Vec<Peer>,
    daemons: Vec<DaemonProcess>,
}

struct StopTarget {
    pid: u32,
    pid_path: PathBuf,
    socket_path: Option<PathBuf>,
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

fn load_real_harnesses() -> Result<BTreeMap<String, HarnessConfig>> {
    let path = Channel::Live.config_path()?;
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("read live config {}", path.display()));
        }
    };
    let document: toml::Table =
        toml::from_str(&text).with_context(|| format!("parse live config {}", path.display()))?;
    let Some(harnesses) = document
        .get("server")
        .and_then(toml::Value::as_table)
        .and_then(|server| server.get("harnesses"))
    else {
        return Ok(BTreeMap::new());
    };
    let harnesses = harnesses
        .as_table()
        .with_context(|| format!("[server.harnesses] in {} must be a table", path.display()))?;
    let mut result = BTreeMap::new();
    for (id, value) in harnesses {
        let config = parse_harness(id, value)
            .with_context(|| format!("invalid harness {id} in {}", path.display()))?;
        result.insert(id.clone(), config);
    }
    Ok(result)
}

fn parse_harness(id: &str, value: &toml::Value) -> Result<HarnessConfig> {
    let table = value
        .as_table()
        .with_context(|| format!("harness {id} must be a table"))?;
    for key in table.keys() {
        ensure!(
            matches!(
                key.as_str(),
                "name" | "command" | "args" | "env" | "settings"
            ),
            "unknown harness field {key:?}"
        );
    }
    let command = table
        .get("command")
        .and_then(toml::Value::as_str)
        .with_context(|| format!("harness {id} needs a string command"))?;
    let name = match table.get("name") {
        Some(value) => Some(
            value
                .as_str()
                .with_context(|| format!("harness {id} name must be a string"))?
                .to_owned(),
        ),
        None => None,
    };
    let args = match table.get("args") {
        Some(value) => value
            .as_array()
            .with_context(|| format!("harness {id} args must be an array"))?
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("harness {id} args must be strings"))
            })
            .collect::<Result<Vec<_>>>()?,
        None => Vec::new(),
    };
    let env = match table.get("env") {
        Some(value) => value
            .as_table()
            .with_context(|| format!("harness {id} env must be a table"))?
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    Ok(HarnessConfig {
        name,
        command: command.to_owned(),
        args,
        env,
        settings: table.get("settings").cloned(),
    })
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

fn write_pid(path: &Path, pid: u32) -> Result<()> {
    fs::write(path, format!("{pid}\n"))
        .with_context(|| format!("write PID file {}", path.display()))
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
