//! Foreground service integration; the server also runs without a service
//! manager.

use std::{
    fs::{self, DirBuilder, Permissions},
    io::ErrorKind,
    os::unix::{
        fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
        net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream},
    },
    path::{Path, PathBuf},
};

use axum::serve::Listener;
use sd_notify::NotifyState;
use tokio::{net::UnixListener, signal::unix::SignalKind};
use tokio_util::sync::CancellationToken;

/// Why the server cannot take its listening socket or talk to the service
/// manager.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("viz accepts at most one Unix activation listener, not {0}")]
    ActivationCount(usize),
    #[error("adopting the systemd Unix listener")]
    Adopt(#[source] std::io::Error),
    #[error(transparent)]
    SocketPath(#[from] viz_config::Error),
    #[error("Unix socket path {0} has no parent directory")]
    NoParent(PathBuf),
    #[error("creating socket directory {path}")]
    CreateDirectory {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("inspecting {path}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("socket directory {0} must be a real directory, not a symlink")]
    SymlinkDirectory(PathBuf),
    #[error(
        "socket directory {0} must be owned by the server user and may not be group- or other-writable"
    )]
    UnsafeDirectory(PathBuf),
    #[error("setting permissions on {path}")]
    Permissions {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("refusing to replace non-socket path {0}")]
    NotASocket(PathBuf),
    #[error("Unix socket {0} is already active; is another viz server running?")]
    InUse(PathBuf),
    #[error("probing existing Unix socket {path}")]
    Probe {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("removing stale Unix socket {path}")]
    RemoveStale {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("binding Unix socket {path}")]
    Bind {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("notifying the service manager")]
    Notify(#[source] std::io::Error),
    #[error("installing the {signal} handler")]
    Signal {
        signal: &'static str,
        #[source]
        source: std::io::Error,
    },
}

type Result<T, E = DaemonError> = std::result::Result<T, E>;

/// Owns a listening socket and, for a self-bound listener, its directory entry.
pub(crate) struct BoundListener {
    listener: UnixListener,
    entry: Option<(PathBuf, u64, u64)>,
}

impl Listener for BoundListener {
    type Addr = tokio::net::unix::SocketAddr;
    type Io = tokio::net::UnixStream;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        Listener::accept(&mut self.listener).await
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

impl Drop for BoundListener {
    fn drop(&mut self) {
        // Unlink while the listener is still bound, before a restart can
        // mistake the old entry for a stale socket.
        if let Some((path, dev, ino)) = &self.entry
            && fs::symlink_metadata(path).is_ok_and(|meta| (meta.dev(), meta.ino()) == (*dev, *ino))
            && let Err(error) = fs::remove_file(path)
            && error.kind() != ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "removing Unix socket");
        }
    }
}

/// Read the activation environment before creating the multithreaded runtime.
pub(crate) fn activated_listener() -> Result<Option<StdUnixListener>> {
    let mut activation = listenfd::ListenFd::from_env();
    let count = activation.len();
    if count > 1 {
        return Err(DaemonError::ActivationCount(count));
    }
    if count == 0 {
        return Ok(None);
    }
    let listener = activation
        .take_unix_listener(0)
        .map_err(DaemonError::Adopt)?;
    if let Some(listener) = &listener {
        listener.set_nonblocking(true).map_err(DaemonError::Adopt)?;
    }
    Ok(listener)
}

/// Adopts an activated Unix listener or binds a fresh `0600` socket in a
/// directory writable only by the server user. Missing directories are created
/// with `0700`. A connect probe determines whether an existing socket is stale.
pub(crate) fn unix_listener(
    path: &Path,
    activated: Option<StdUnixListener>,
) -> Result<BoundListener> {
    if let Some(listener) = activated {
        let listener = UnixListener::from_std(listener).map_err(DaemonError::Adopt)?;
        return Ok(BoundListener {
            listener,
            entry: None,
        });
    }
    viz_config::validate_socket_path(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| DaemonError::NoParent(path.to_owned()))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|source| DaemonError::CreateDirectory {
            path: parent.to_owned(),
            source,
        })?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|source| DaemonError::Inspect {
        path: parent.to_owned(),
        source,
    })?;
    if !parent_meta.file_type().is_dir() {
        return Err(DaemonError::SymlinkDirectory(parent.to_owned()));
    }
    if parent_meta.uid() != rustix::process::geteuid().as_raw() || parent_meta.mode() & 0o022 != 0 {
        return Err(DaemonError::UnsafeDirectory(parent.to_owned()));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(DaemonError::NotASocket(path.to_owned()));
            }
            match StdUnixStream::connect(path) {
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    fs::remove_file(path).map_err(|source| DaemonError::RemoveStale {
                        path: path.to_owned(),
                        source,
                    })?;
                }
                Ok(_) => return Err(DaemonError::InUse(path.to_owned())),
                Err(source) => {
                    return Err(DaemonError::Probe {
                        path: path.to_owned(),
                        source,
                    });
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(DaemonError::Inspect {
                path: path.to_owned(),
                source,
            });
        }
    }
    let listener = UnixListener::bind(path).map_err(|source| DaemonError::Bind {
        path: path.to_owned(),
        source,
    })?;
    let meta = fs::symlink_metadata(path).map_err(|source| DaemonError::Inspect {
        path: path.to_owned(),
        source,
    })?;
    let bound = BoundListener {
        listener,
        entry: Some((path.to_owned(), meta.dev(), meta.ino())),
    };
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(|source| {
        DaemonError::Permissions {
            path: path.to_owned(),
            source,
        }
    })?;
    Ok(bound)
}

pub(crate) fn ready(status: &str) -> Result<()> {
    sd_notify::notify(&[NotifyState::Ready, NotifyState::Status(status)])
        .map_err(DaemonError::Notify)
}

pub(crate) fn shutdown_signals(stop: CancellationToken) -> Result<tokio::task::JoinHandle<()>> {
    let handler = |kind, signal: &'static str| {
        tokio::signal::unix::signal(kind).map_err(|source| DaemonError::Signal { signal, source })
    };
    let mut terminate = handler(SignalKind::terminate(), "SIGTERM")?;
    let mut interrupt = handler(SignalKind::interrupt(), "SIGINT")?;
    Ok(tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
        if let Err(error) = sd_notify::notify(&[
            NotifyState::Stopping,
            NotifyState::Status("Stopping ACP threads"),
        ]) {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "notifying the service manager of shutdown"
            );
        }
        stop.cancel();
    }))
}
