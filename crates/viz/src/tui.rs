use std::path::PathBuf;

use viz_protocol::ThreadId;

use crate::error::{Error, Exit, Result};
pub async fn run(
    config: Option<PathBuf>,
    thread: Option<ThreadId>,
    prompt: Option<String>,
) -> Result<Exit> {
    let endpoint = viz_client::Endpoint::resolve(None, config.as_deref())?;
    viz_tui::run(config, endpoint, thread, prompt)
        .await
        .map_err(|error| Error::Tui(error.to_string()))?;
    Ok(Exit::Success)
}
