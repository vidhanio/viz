//! Starts this machine's server when a client finds none, so opening viz is
//! all it takes to get going again after a reboot: the server continues the
//! turns it was running (see AGENTS.md).

use std::{
    fs::File,
    io::ErrorKind,
    os::unix::{net::UnixStream, process::CommandExt as _},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use viz_client::Endpoint;

use crate::error::{Error, Result};

/// How long a starting server has to accept connections.
const STARTUP: Duration = Duration::from_secs(15);

/// Starts the server `endpoint` names when it is this machine's own server
/// and nothing answers on its socket. A server started concurrently by
/// another client is harmless: the state directory admits one, the other
/// exits, and both clients connect to the survivor.
pub fn ensure(config: Option<&Path>, endpoint: &Endpoint) -> Result<()> {
    let Endpoint::Unix(path) = endpoint else {
        return Ok(());
    };
    if answers(path.as_path())? || viz_server::socket(config)? != *path {
        return Ok(());
    }
    let path = path.as_path();
    let log_path = viz_config::StateRoot::load(config)?
        .logs()?
        .join("server.log");
    let log = File::create(&log_path).map_err(|source| Error::Write {
        path: log_path.clone(),
        source,
    })?;
    let mut command = Command::new(std::env::current_exe().map_err(Error::Spawn)?);
    command.arg("server");
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    let mut server = command
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(Error::Spawn)?)
        .stderr(log)
        // Its own process group: a terminal's Ctrl-C reaches the client only.
        .process_group(0)
        .spawn()
        .map_err(Error::Spawn)?;
    let deadline = Instant::now() + STARTUP;
    while !answers(path)? {
        if server.try_wait().map_err(Error::Spawn)?.is_some() || Instant::now() >= deadline {
            return Err(Error::ServerStart { log: log_path });
        }
        thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

/// Whether a server accepts connections on `path`.
fn answers(path: &Path) -> Result<bool> {
    match UnixStream::connect(path) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(source) => Err(Error::Check {
            path: path.to_owned(),
            source,
        }),
    }
}
