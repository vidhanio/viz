//! Commands for sessions no process has open, through a short-lived harness
//! process: delete or archive one.

use std::{path::Path, time::Duration};

use crate::{HarnessConfig, Harnesses, UpdateSink, client::Disposable, error::Result};

/// Bounds the disposable process.
const TIMEOUT: Duration = Duration::from_secs(30);

/// What to do with a saved session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Housekeeping {
    Delete,
    Archive,
    Unarchive,
}

/// Starts the harness in `cwd` and applies `command` to session `id`.
/// Returns whether the harness supports the command; one that does not is
/// left alone.
///
/// # Errors
/// When the harness fails to start, refuses the command, or times out.
pub async fn housekeep(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    cwd: &Path,
    id: &str,
    command: Housekeeping,
) -> Result<bool> {
    Disposable {
        harnesses,
        config,
        cwd,
        timeout: TIMEOUT,
        updates: UpdateSink::Ignore,
    }
    .run(async |agent| {
        let capabilities = agent.capabilities();
        match command {
            Housekeeping::Delete if capabilities.delete => agent.delete_session(id).await.map(drop),
            Housekeeping::Archive if capabilities.archive => {
                agent.archive_session(id).await.map(drop)
            }
            Housekeeping::Unarchive if capabilities.archive => {
                agent.unarchive_session(id).await.map(drop)
            }
            Housekeeping::Delete | Housekeeping::Archive | Housekeeping::Unarchive => {
                return Ok(false);
            }
        }?;
        Ok(true)
    })
    .await
}
