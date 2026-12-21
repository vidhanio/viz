use std::path::PathBuf;

use viz_protocol::ThreadId;

use crate::error::{Error, Exit, Result};
pub async fn run(
    config: Option<PathBuf>,
    thread: Option<ThreadId>,
    prompt: Option<String>,
    on: Option<String>,
) -> Result<Exit> {
    let client_config = viz_client::ClientConfig::load(config.as_deref())?;
    let target = client_config.select_target(config.as_deref(), on.as_deref())?;
    viz_tui::run(config, target.endpoint, thread, prompt)
        .await
        .map_err(|error| Error::Tui(error.to_string()))?;
    Ok(Exit::Success)
}
