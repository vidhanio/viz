//! The `[server]` configuration table and its defaults.

use std::collections::BTreeMap;

use serde::Deserialize;
use viz_acp::HarnessConfig;
use viz_config::{SocketPath, Tailnet};

const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
const DEFAULT_MAX_IDLE_HARNESSES: usize = 4;

const fn default_idle_timeout_secs() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}

const fn default_max_idle_harnesses() -> usize {
    DEFAULT_MAX_IDLE_HARNESSES
}

#[derive(Debug, Deserialize)]
pub(super) struct ServerSettings {
    pub(super) environment: Option<String>,
    pub(super) socket: Option<SocketPath>,
    pub(super) state_dir: Option<std::path::PathBuf>,
    pub(super) tailnet: Option<Tailnet>,
    #[serde(default = "default_idle_timeout_secs")]
    pub(super) idle_timeout_secs: u64,
    #[serde(default = "default_max_idle_harnesses")]
    pub(super) max_idle_harnesses: usize,
    #[serde(default)]
    pub(super) harnesses: BTreeMap<String, HarnessConfig>,
    pub(super) default_harness: Option<String>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            environment: None,
            socket: None,
            state_dir: None,
            tailnet: None,
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            max_idle_harnesses: DEFAULT_MAX_IDLE_HARNESSES,
            harnesses: BTreeMap::new(),
            default_harness: None,
        }
    }
}
