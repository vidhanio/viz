//! Typed sandbox `config.toml` construction and serialization.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::sandbox::SandboxDir;

/// One `[server.harnesses.<id>]` table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessConfig {
    /// Display name shown by clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Executable to launch.
    pub command: String,
    /// Command-line arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables (`Secret` tables in config form).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, toml::Value>,
    /// Optional idle timeout override for this harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Optional default settings for threads using this harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<toml::Value>,
}

impl HarnessConfig {
    /// A harness running `command` with no arguments or extra environment.
    #[must_use]
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            name: None,
            command: command.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            idle_timeout_secs: None,
            settings: None,
        }
    }

    /// Sets the display name.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the command arguments.
    #[must_use]
    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the optional default settings table.
    #[must_use]
    pub fn with_settings(mut self, settings: toml::Value) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Sets the optional idle timeout override in seconds.
    #[must_use]
    pub const fn with_idle_timeout_secs(mut self, idle_timeout_secs: u64) -> Self {
        self.idle_timeout_secs = Some(idle_timeout_secs);
        self
    }
}

/// A harness config paired with its `[server.harnesses.<id>]` key.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedHarness {
    /// Table key under `[server.harnesses]`.
    pub id: String,
    /// Harness table contents.
    pub config: HarnessConfig,
}

impl NamedHarness {
    /// Pairs `config` with its `[server.harnesses.<id>]` key.
    #[must_use]
    pub fn new(id: impl Into<String>, config: HarnessConfig) -> Self {
        Self {
            id: id.into(),
            config,
        }
    }

    /// Renders just this harness table as TOML text.
    ///
    /// # Errors
    /// Returns an error if the harness cannot be serialized to TOML.
    pub fn to_toml(&self) -> Result<String> {
        #[derive(Serialize)]
        struct Document<'a> {
            server: Server<'a>,
        }
        #[derive(Serialize)]
        struct Server<'a> {
            harnesses: BTreeMap<&'a str, &'a HarnessConfig>,
        }
        let mut harnesses = BTreeMap::new();
        harnesses.insert(self.id.as_str(), &self.config);
        toml::to_string(&Document {
            server: Server { harnesses },
        })
        .with_context(|| format!("serialize harness {}", self.id))
    }
}

/// A configured peer environment table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentConfig {
    /// Endpoint string, e.g. `unix:/path/to/rpc.sock` or `local`.
    pub endpoint: String,
}

/// The `[server]` table for a sandbox daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Environment identity.
    pub environment: String,
    /// Local Unix socket path.
    pub socket: PathBuf,
    /// Writable state directory.
    pub state_dir: PathBuf,
    /// Default working directory for projectless threads.
    pub cwd: PathBuf,
    /// Default harness id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_harness: Option<String>,
    /// Default idle timeout for harness sessions, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Maximum warm idle harness sessions kept across all threads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_idle_harnesses: Option<usize>,
    /// How long startup waits for initial harness probes, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_grace_ms: Option<u64>,
    /// How long admission waits for a probing harness, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_wait_ms: Option<u64>,
    /// Late-update settle cap for startup probes, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_settle_ms: Option<u64>,
    /// Harness definitions keyed by id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessConfig>,
}

/// A typed `config.toml` for an isolated sandbox daemon.
#[derive(Debug, Clone, PartialEq)]
pub struct SandboxConfig {
    /// `[server]` table.
    pub server: ServerConfig,
    /// `[environments.<name>]` peer tables.
    pub environments: BTreeMap<String, EnvironmentConfig>,
    /// Raw TOML appendix for extra tables (`[bots.*]`, harness env, ...).
    pub extra_toml: String,
}

impl SandboxConfig {
    /// Starts building a sandbox config for `environment` in `dir`.
    #[must_use]
    pub fn builder(environment: impl Into<String>, dir: &SandboxDir) -> ConfigBuilder {
        ConfigBuilder::new(environment, dir)
    }

    /// Serializes the config to TOML text.
    ///
    /// # Errors
    /// Returns an error if serialization fails.
    pub fn to_toml(&self) -> Result<String> {
        #[derive(Serialize)]
        struct Document<'a> {
            server: &'a ServerConfig,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            environments: &'a BTreeMap<String, EnvironmentConfig>,
        }
        let mut text = toml::to_string(&Document {
            server: &self.server,
            environments: &self.environments,
        })
        .context("serialize sandbox config")?;
        let extra = self.extra_toml.trim();
        if !extra.is_empty() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
            text.push_str(extra);
            text.push('\n');
        }
        Ok(text)
    }

    /// Serializes and writes the config to `path`.
    ///
    /// # Errors
    /// Returns an error if serialization or writing fails.
    pub fn write(&self, path: &Path) -> Result<()> {
        let text = self.to_toml()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create config directory {}", parent.display()))?;
        }
        fs::write(path, text).with_context(|| format!("write sandbox config {}", path.display()))
    }
}

/// Builder for [`SandboxConfig`].
#[derive(Debug, Clone)]
pub struct ConfigBuilder {
    config: SandboxConfig,
}

impl ConfigBuilder {
    /// Starts a config with `environment` and standard paths under `dir`.
    #[must_use]
    pub fn new(environment: impl Into<String>, dir: &SandboxDir) -> Self {
        let root = dir.path();
        Self {
            config: SandboxConfig {
                server: ServerConfig {
                    environment: environment.into(),
                    socket: root.join("rpc.sock"),
                    state_dir: root.join("state"),
                    cwd: root.join("work"),
                    default_harness: None,
                    idle_timeout_secs: None,
                    max_idle_harnesses: None,
                    boot_grace_ms: None,
                    harness_wait_ms: None,
                    probe_settle_ms: None,
                    harnesses: BTreeMap::new(),
                },
                environments: BTreeMap::new(),
                extra_toml: String::new(),
            },
        }
    }

    /// Sets `[server] environment`.
    #[must_use]
    pub fn environment(mut self, environment: impl Into<String>) -> Self {
        self.config.server.environment = environment.into();
        self
    }

    /// Sets `[server] socket`.
    #[must_use]
    pub fn socket(mut self, socket: impl Into<PathBuf>) -> Self {
        self.config.server.socket = socket.into();
        self
    }

    /// Sets `[server] state_dir`.
    #[must_use]
    pub fn state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.config.server.state_dir = state_dir.into();
        self
    }

    /// Sets `[server] cwd`.
    #[must_use]
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.config.server.cwd = cwd.into();
        self
    }

    /// Sets `[server] default_harness`.
    #[must_use]
    pub fn default_harness(mut self, id: impl Into<String>) -> Self {
        self.config.server.default_harness = Some(id.into());
        self
    }

    /// Sets `[server] idle_timeout_secs`.
    #[must_use]
    pub const fn idle_timeout_secs(mut self, idle_timeout_secs: u64) -> Self {
        self.config.server.idle_timeout_secs = Some(idle_timeout_secs);
        self
    }

    /// Sets `[server] max_idle_harnesses`.
    #[must_use]
    pub const fn max_idle_harnesses(mut self, max_idle_harnesses: usize) -> Self {
        self.config.server.max_idle_harnesses = Some(max_idle_harnesses);
        self
    }

    /// Sets `[server] boot_grace_ms`.
    #[must_use]
    pub const fn boot_grace_ms(mut self, boot_grace_ms: u64) -> Self {
        self.config.server.boot_grace_ms = Some(boot_grace_ms);
        self
    }

    /// Sets `[server] harness_wait_ms`.
    #[must_use]
    pub const fn harness_wait_ms(mut self, harness_wait_ms: u64) -> Self {
        self.config.server.harness_wait_ms = Some(harness_wait_ms);
        self
    }

    /// Sets `[server] probe_settle_ms`.
    #[must_use]
    pub const fn probe_settle_ms(mut self, probe_settle_ms: u64) -> Self {
        self.config.server.probe_settle_ms = Some(probe_settle_ms);
        self
    }

    /// Adds a named harness table.
    #[must_use]
    pub fn harness(mut self, harness: NamedHarness) -> Self {
        self.config
            .server
            .harnesses
            .insert(harness.id, harness.config);
        self
    }

    /// Adds a harness table under `id`.
    #[must_use]
    pub fn harness_config(mut self, id: impl Into<String>, config: HarnessConfig) -> Self {
        self.config.server.harnesses.insert(id.into(), config);
        self
    }

    /// Adds `[environments.<name>]` pointing at `endpoint`.
    #[must_use]
    pub fn peer(mut self, name: impl Into<String>, endpoint: impl Into<String>) -> Self {
        self.config.environments.insert(
            name.into(),
            EnvironmentConfig {
                endpoint: endpoint.into(),
            },
        );
        self
    }

    /// Appends raw TOML after the serialized tables.
    #[must_use]
    pub fn extra_toml(mut self, extra: impl Into<String>) -> Self {
        let extra = extra.into();
        if !self.config.extra_toml.is_empty() && !extra.is_empty() {
            self.config.extra_toml.push('\n');
        }
        self.config.extra_toml.push_str(&extra);
        self
    }

    /// Finishes building the config.
    #[must_use]
    pub fn build(self) -> SandboxConfig {
        self.config
    }
}
