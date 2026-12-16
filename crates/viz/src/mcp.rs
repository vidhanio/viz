//! `viz mcp`: a thread's viz tools over stdio MCP, backed by the daemon socket.

use rmcp::{ServiceExt as _, transport::stdio};
use viz_protocol::ThreadId;

use crate::{
    context::Context,
    error::{Error, Result},
};

/// One thread's stdio MCP bridge to the daemon.
#[derive(Debug, Clone)]
pub struct McpBridge;

impl McpBridge {
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the MCP service must stay alive until its stdio peer closes"
    )]
    pub async fn relay(
        config: Option<std::path::PathBuf>,
        on: Option<String>,
        thread: ThreadId,
    ) -> Result<()> {
        let context = Context::connect_mcp(config, on).await?;
        let service = context.mcp_service(thread);
        let running = service
            .serve(stdio())
            .await
            .map_err(|error| Error::Mcp(error.to_string()))?;
        match running.waiting().await {
            Ok(quit) => drop(quit),
            Err(error) => return Err(Error::Mcp(error.to_string())),
        }
        Ok(())
    }
}
