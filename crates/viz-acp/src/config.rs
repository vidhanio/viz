//! Harness launch configuration.

use std::collections::BTreeMap;

use serde::Deserialize;
use viz_config::Secret;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    pub name: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, Secret>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Static admission group for this harness's runs. The server validates
    /// that the group exists.
    pub quota_group: Option<String>,
    /// Per-model admission groups, overriding [`Self::quota_group`]. Keys are
    /// model ids as reported by the harness.
    #[serde(default)]
    pub quota_models: BTreeMap<String, String>,
}
