//! Per-session MCP tool construction for harness sessions.

use std::path::{Path, PathBuf};

use viz_acp::{McpStdio, McpTools};
use viz_config::Endpoint;
use viz_protocol::ThreadId;

/// Creates the shared MCP service and stdio fallback command for each session.
#[derive(Debug, Clone)]
pub struct ThreadTools {
    environment: String,
    endpoint: Endpoint,
    command: PathBuf,
    config: Option<PathBuf>,
}

impl ThreadTools {
    /// Builds the tool factory for this server's local socket and config.
    #[must_use]
    pub(crate) fn new(environment: &str, endpoint: Endpoint, config: Option<&Path>) -> Self {
        let command = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("viz"));
        let config = config.map_or_else(
            || {
                if std::env::var_os(viz_config::CONFIG_ENV).is_some() {
                    viz_config::config_path(None)
                        .ok()
                        .map(|path| std::path::absolute(&path).unwrap_or(path))
                } else {
                    None
                }
            },
            |path| Some(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())),
        );
        Self {
            environment: environment.to_owned(),
            endpoint,
            command,
            config,
        }
    }

    /// Creates the MCP service for one session acting as `thread`.
    #[must_use]
    pub(crate) fn mcp_tools(&self, thread: &ThreadId) -> McpTools {
        let service = viz_rpc::McpService::lazy(
            self.endpoint.clone(),
            self.environment.clone(),
            thread.clone(),
        );
        McpTools::new(
            service,
            McpStdio {
                command: self.command.clone(),
                args: self.stdio_args(thread),
                env: Vec::new(),
            },
        )
    }

    fn stdio_args(&self, thread: &ThreadId) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(config) = &self.config {
            args.push("--config".to_owned());
            args.push(config.to_string_lossy().into_owned());
        }
        args.push("mcp".to_owned());
        args.push("--thread".to_owned());
        args.push(thread.to_string());
        args
    }
}
