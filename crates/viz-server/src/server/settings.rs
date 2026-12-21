//! The `[server]` configuration table and its defaults.

use std::collections::BTreeMap;

use serde::Deserialize;
use viz_acp::HarnessConfig;
use viz_config::{SocketPath, Tailnet};

use super::ServeError;

const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
const DEFAULT_MAX_IDLE_HARNESSES: usize = 4;
const DEFAULT_BOOT_GRACE_MS: u64 = 3_000;
const DEFAULT_HARNESS_WAIT_MS: u64 = 10_000;
const DEFAULT_PROBE_SETTLE_MS: u64 = 2_000;

const fn default_idle_timeout_secs() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}

const fn default_max_idle_harnesses() -> usize {
    DEFAULT_MAX_IDLE_HARNESSES
}

const fn default_boot_grace_ms() -> u64 {
    DEFAULT_BOOT_GRACE_MS
}

const fn default_harness_wait_ms() -> u64 {
    DEFAULT_HARNESS_WAIT_MS
}

const fn default_probe_settle_ms() -> u64 {
    DEFAULT_PROBE_SETTLE_MS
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
    /// How long `Server::start` waits for initial harness probes.
    #[serde(default = "default_boot_grace_ms")]
    pub(super) boot_grace_ms: u64,
    /// How long admission requests wait for a probing harness.
    #[serde(default = "default_harness_wait_ms")]
    pub(super) harness_wait_ms: u64,
    /// How long startup probes settle late options and commands.
    #[serde(default = "default_probe_settle_ms")]
    pub(super) probe_settle_ms: u64,
    #[serde(default)]
    pub(super) harnesses: BTreeMap<String, HarnessConfig>,
    pub(super) default_harness: Option<String>,
}

impl ServerSettings {
    pub(super) fn validate_harness_ids(&self) -> Result<(), ServeError> {
        for id in self.harnesses.keys() {
            validate_harness_id(id)?;
        }
        if let Some(default) = &self.default_harness {
            validate_harness_id(default)?;
        }
        Ok(())
    }
}

/// Harness identifiers become a component of `$STATE/probe/<id>/`, so they
/// must be a safe single path component.
fn validate_harness_id(id: &str) -> Result<(), ServeError> {
    let safe = !id.is_empty()
        && id != "."
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && !id.contains('\0');
    if safe {
        Ok(())
    } else {
        Err(ServeError::Refused(format!(
            "invalid harness ID {id:?}: expected a safe path component"
        )))
    }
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
            boot_grace_ms: DEFAULT_BOOT_GRACE_MS,
            harness_wait_ms: DEFAULT_HARNESS_WAIT_MS,
            probe_settle_ms: DEFAULT_PROBE_SETTLE_MS,
            harnesses: BTreeMap::new(),
            default_harness: None,
        }
    }
}

/// A validated environment identifier safe to use as one component of the
/// state directory path. Only ASCII letters, digits, `-`, and `_` are allowed,
/// rejecting absolute paths, `..`, and path separators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EnvironmentId(pub(super) String);

impl EnvironmentId {
    pub(super) fn parse(value: String) -> Result<Self, ServeError> {
        let valid = !value.is_empty()
            && value.len() <= 64
            && value
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if valid {
            Ok(Self(value))
        } else {
            Err(ServeError::Refused(format!(
                "invalid environment ID {value:?}: expected an identifier"
            )))
        }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::validate_harness_id;

    #[test]
    fn harness_ids_cannot_escape_the_probe_directory() {
        for valid in ["echo", "claude-code", "codex_2", "a.b"] {
            assert!(validate_harness_id(valid).is_ok(), "{valid}");
        }
        for invalid in ["", "/", "\\", "..", "../escape", "a/b", "a\\b", ".", "a..b"] {
            assert!(validate_harness_id(invalid).is_err(), "{invalid:?}");
        }
    }
}
