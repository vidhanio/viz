use std::path::PathBuf;

use viz_protocol::ThreadId;

use crate::error::{Error, Exit, Result};
pub async fn run(
    config: Option<PathBuf>,
    thread: Option<ThreadId>,
    prompt: Option<String>,
) -> Result<Exit> {
    let target = viz_client::ClientConfig::resolve_target(config.as_deref(), None, None)?;
    viz_tui::run(config, target.endpoint, thread, prompt)
        .await
        .map_err(|error| Error::Tui(error.to_string()))?;
    Ok(Exit::Success)
}
