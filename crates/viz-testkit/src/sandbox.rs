//! Private sandbox directories with standard isolated paths.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, bail};
use tempfile::TempDir;
use viz_config::SocketPath;

use crate::fixture::coverage_env;

/// Safe inherited TLS, locale, and temporary-directory variables forwarded to
/// isolated child environments (needed for `--real` TLS on NixOS).
const SAFE_INHERITED_ENV: &[&str] = &[
    "SSL_CERT_FILE",
    "NIX_SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "TMPDIR",
    "LANG",
    "LC_ALL",
];

/// A private (`0700`) sandbox directory with standard isolated paths.
///
/// Ephemeral directories are removed on drop; named directories stay on disk.
/// Both validate that the default socket path fits the Unix socket limit.
#[derive(Debug)]
pub struct SandboxDir {
    root: PathBuf,
    _ephemeral: Option<TempDir>,
}

impl SandboxDir {
    /// Creates an ephemeral private sandbox directory removed on drop.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created or its socket path
    /// exceeds the platform limit.
    pub fn ephemeral() -> Result<Self> {
        let dir = tempfile::tempdir().context("create ephemeral sandbox directory")?;
        ensure_private_dir(dir.path())?;
        let sandbox = Self {
            root: dir.path().to_path_buf(),
            _ephemeral: Some(dir),
        };
        sandbox.validate_default_socket()?;
        Ok(sandbox)
    }

    /// Creates an ephemeral private sandbox inside `parent` with `prefix`.
    ///
    /// # Errors
    /// Returns an error if `parent` cannot be created, the directory cannot
    /// be created, or its socket path exceeds the platform limit.
    pub fn ephemeral_in(parent: &Path, prefix: &str) -> Result<Self> {
        fs::create_dir_all(parent)
            .with_context(|| format!("create sandbox parent {}", parent.display()))?;
        let dir = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent)
            .with_context(|| format!("create ephemeral sandbox in {}", parent.display()))?;
        ensure_private_dir(dir.path())?;
        let sandbox = Self {
            root: dir.path().to_path_buf(),
            _ephemeral: Some(dir),
        };
        sandbox.validate_default_socket()?;
        Ok(sandbox)
    }

    /// Opens or creates a named private (`0700`) sandbox directory left on
    /// disk when dropped.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created or made private,
    /// or its socket path exceeds the platform limit.
    pub fn named(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        ensure_private_dir(&root)?;
        let sandbox = Self {
            root,
            _ephemeral: None,
        };
        sandbox.validate_default_socket()?;
        Ok(sandbox)
    }

    /// The sandbox root directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// `config.toml` inside the sandbox root.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// A validated Unix socket path inside the sandbox root.
    ///
    /// # Errors
    /// Returns an error if `name` is not a valid socket path or exceeds the
    /// platform socket limit.
    pub fn socket_path(&self, name: &str) -> Result<PathBuf> {
        let path = self.root.join(name);
        SocketPath::new(path.clone())
            .with_context(|| format!("invalid sandbox socket path {}", path.display()))?;
        Ok(path)
    }

    /// The default `rpc.sock` path inside the sandbox root.
    ///
    /// # Errors
    /// Returns an error if the socket path exceeds the platform limit.
    pub fn default_socket(&self) -> Result<PathBuf> {
        self.socket_path("rpc.sock")
    }

    /// `server.log` inside the sandbox root.
    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.root.join("server.log")
    }

    /// Default work directory.
    #[must_use]
    pub fn work_dir(&self) -> PathBuf {
        self.root.join("work")
    }

    /// Isolated `$HOME` for daemon subprocesses.
    #[must_use]
    pub fn home_dir(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Isolated `$XDG_CONFIG_HOME` for daemon subprocesses.
    #[must_use]
    pub fn xdg_config_dir(&self) -> PathBuf {
        self.root.join("xdg-config")
    }

    /// Isolated `$XDG_STATE_HOME` for daemon subprocesses.
    #[must_use]
    pub fn xdg_state_dir(&self) -> PathBuf {
        self.root.join("xdg-state")
    }

    /// Isolated `$XDG_RUNTIME_DIR` for daemon subprocesses.
    #[must_use]
    pub fn xdg_runtime_dir(&self) -> PathBuf {
        self.root.join("xdg-runtime")
    }

    /// Default state directory.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    /// Creates the standard work and isolated environment directories.
    ///
    /// # Errors
    /// Returns an error if a directory cannot be created.
    pub fn prepare_layout(&self) -> Result<()> {
        prepare_layout(&self.root)
    }

    /// Configures `command` with the sandbox's isolated environment.
    pub fn configure_command(&self, command: &mut Command, viz_binary: &Path) {
        configure_command(&self.root, command, viz_binary);
    }

    /// Configures `command` with the sandbox's isolated environment plus
    /// selected forwarded variables (`--real` harness secrets).
    pub fn configure_command_with_env(
        &self,
        command: &mut Command,
        viz_binary: &Path,
        extra_env: &BTreeMap<String, OsString>,
    ) {
        configure_command_with_env(&self.root, command, viz_binary, extra_env);
    }

    /// Removes the sandbox directory and its contents.
    ///
    /// # Errors
    /// Returns an error if removal fails for any reason other than the
    /// directory already being absent.
    pub fn remove(&self) -> Result<()> {
        match fs::remove_dir_all(&self.root) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("remove sandbox {}", self.root.display()))
            }
        }
    }

    fn validate_default_socket(&self) -> Result<()> {
        self.default_socket().map(|_| ())
    }
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                bail!("sandbox path {} is not a directory", path.display());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .with_context(|| format!("create sandbox directory {}", path.display()))?;
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect sandbox directory {}", path.display()));
        }
    }
    fs::set_permissions(path, Permissions::from_mode(0o700))
        .with_context(|| format!("make sandbox directory private {}", path.display()))
}

pub fn prepare_layout(root: &Path) -> Result<()> {
    for dir in [
        root.join("work"),
        root.join("home"),
        root.join("xdg-config"),
        root.join("xdg-state"),
        root.join("xdg-runtime"),
    ] {
        ensure_private_dir(&dir)?;
    }
    Ok(())
}

pub fn configure_command(root: &Path, command: &mut Command, viz_binary: &Path) {
    configure_command_with_env(root, command, viz_binary, &BTreeMap::new());
}

pub fn configure_command_with_env(
    root: &Path,
    command: &mut Command,
    viz_binary: &Path,
    extra_env: &BTreeMap<String, OsString>,
) {
    command.current_dir(root.join("work"));
    command.env_clear();
    command.env("HOME", root.join("home"));
    command.env("XDG_CONFIG_HOME", root.join("xdg-config"));
    command.env("XDG_STATE_HOME", root.join("xdg-state"));
    command.env("XDG_RUNTIME_DIR", root.join("xdg-runtime"));
    command.env("PATH", path_with_viz(viz_binary));
    command.env_remove("VIZ_THREAD");
    for name in SAFE_INHERITED_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    for (name, value) in coverage_env() {
        command.env(name, value);
    }
    for (name, value) in extra_env {
        if !is_reserved_env(name) {
            command.env(name, value);
        }
    }
}

/// Whether `name` is reserved by the sandbox environment and must never be
/// overridden by forwarded `--real` harness variables.
#[must_use]
pub fn is_reserved_env(name: &str) -> bool {
    matches!(
        name,
        "HOME"
            | "PATH"
            | "LLVM_PROFILE_FILE"
            | "VIZ_CONFIG"
            | "VIZ_THREAD"
            | "VIZ_DEV_SANDBOX"
            | "VIZ_LIVE"
    ) || name.starts_with("XDG_")
        || name.starts_with("CARGO_LLVM_COV")
}

/// Prepends the `viz` binary's directory to the inherited `$PATH`.
#[must_use]
pub fn path_with_viz(viz_binary: &Path) -> OsString {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let dirs = viz_binary
        .parent()
        .map(Path::to_path_buf)
        .into_iter()
        .chain(std::env::split_paths(&inherited));
    std::env::join_paths(dirs).unwrap_or(inherited)
}
