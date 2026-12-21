//! Loading real harness definitions from the live config for `--real`.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
};

use anyhow::{Context as _, Result, ensure};
use viz_config::Channel;
use viz_testkit::{HarnessConfig, is_reserved_env};

pub struct RealHarnesses {
    pub configs: BTreeMap<String, HarnessConfig>,
    pub forwarded_env: BTreeMap<String, OsString>,
}

impl RealHarnesses {
    const fn empty() -> Self {
        Self {
            configs: BTreeMap::new(),
            forwarded_env: BTreeMap::new(),
        }
    }
}

pub fn load_real_harnesses(real: bool) -> Result<RealHarnesses> {
    if !real {
        return Ok(RealHarnesses::empty());
    }
    let path = Channel::Live.config_path()?;
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RealHarnesses::empty());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("read live config {}", path.display()));
        }
    };
    let document: toml::Table =
        toml::from_str(&text).with_context(|| format!("parse live config {}", path.display()))?;
    let Some(harnesses) = document
        .get("server")
        .and_then(toml::Value::as_table)
        .and_then(|server| server.get("harnesses"))
    else {
        return Ok(RealHarnesses::empty());
    };
    let harnesses = harnesses
        .as_table()
        .with_context(|| format!("[server.harnesses] in {} must be a table", path.display()))?;
    let mut configs = BTreeMap::new();
    for (id, value) in harnesses {
        let config = parse_harness(id, value)
            .with_context(|| format!("invalid harness {id} in {}", path.display()))?;
        configs.insert(id.clone(), config);
    }
    let forwarded_env = referenced_secret_env(&configs);
    Ok(RealHarnesses {
        configs,
        forwarded_env,
    })
}

fn referenced_secret_env(configs: &BTreeMap<String, HarnessConfig>) -> BTreeMap<String, OsString> {
    let mut names = BTreeSet::new();
    for config in configs.values() {
        for secret in config.env.values() {
            if let Some(name) = secret
                .as_table()
                .and_then(|table| table.get("env"))
                .and_then(toml::Value::as_str)
                && !is_reserved_env(name)
            {
                names.insert(name.to_owned());
            }
        }
    }
    names
        .into_iter()
        .filter_map(|name| std::env::var_os(&name).map(|value| (name, value)))
        .collect()
}

fn parse_harness(id: &str, value: &toml::Value) -> Result<HarnessConfig> {
    let table = value
        .as_table()
        .with_context(|| format!("harness {id} must be a table"))?;
    for key in table.keys() {
        ensure!(
            matches!(
                key.as_str(),
                "name" | "command" | "args" | "env" | "idle_timeout_secs" | "settings"
            ),
            "unknown harness field {key:?}"
        );
    }
    let command = table
        .get("command")
        .and_then(toml::Value::as_str)
        .with_context(|| format!("harness {id} needs a string command"))?;
    let name = match table.get("name") {
        Some(value) => Some(
            value
                .as_str()
                .with_context(|| format!("harness {id} name must be a string"))?
                .to_owned(),
        ),
        None => None,
    };
    let args = match table.get("args") {
        Some(value) => value
            .as_array()
            .with_context(|| format!("harness {id} args must be an array"))?
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("harness {id} args must be strings"))
            })
            .collect::<Result<Vec<_>>>()?,
        None => Vec::new(),
    };
    let env = match table.get("env") {
        Some(value) => value
            .as_table()
            .with_context(|| format!("harness {id} env must be a table"))?
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        None => BTreeMap::new(),
    };
    let idle_timeout_secs = optional_secs(id, table, "idle_timeout_secs")?;
    Ok(HarnessConfig {
        name,
        command: command.to_owned(),
        args,
        env,
        idle_timeout_secs,
        settings: table.get("settings").cloned(),
    })
}

fn optional_secs(id: &str, table: &toml::Table, field: &str) -> Result<Option<u64>> {
    let Some(value) = table.get(field) else {
        return Ok(None);
    };
    let seconds = value
        .as_integer()
        .and_then(|seconds| u64::try_from(seconds).ok())
        .with_context(|| format!("harness {id} {field} must be a non-negative integer"))?;
    Ok(Some(seconds))
}
