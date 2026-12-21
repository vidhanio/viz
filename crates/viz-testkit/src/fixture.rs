//! Shared `echo_acp.py` fixture helpers and coverage environment forwarding.

use std::{collections::BTreeMap, path::Path};

use crate::config::{HarnessConfig, NamedHarness};

/// Absolute path to the deterministic `echo_acp.py` fixture.
#[must_use]
pub fn echo_acp_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../viz/tests/fixtures/echo_acp.py")
}

/// Builds a `[server.harnesses.<id>]` entry running `echo_acp.py`.
///
/// Coverage environment is passed through `env NAME=VALUE` arguments because
/// the server clears inherited harness environments.
#[must_use]
pub fn echo_harness(id: &str, name: &str, extra_args: &[&str]) -> NamedHarness {
    let mut args = coverage_env()
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>();
    args.push("python3".to_owned());
    args.push(echo_acp_path().to_string_lossy().into_owned());
    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    NamedHarness::new(
        id,
        HarnessConfig {
            name: Some(name.to_owned()),
            command: "env".to_owned(),
            args,
            env: BTreeMap::new(),
            settings: None,
        },
    )
}

/// Coverage instrumentation environment inherited by child processes; empty
/// outside coverage runs.
#[must_use]
pub fn coverage_env() -> Vec<(String, String)> {
    let mut variables: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            let value = value.into_string().ok()?;
            (name == "LLVM_PROFILE_FILE" || name.starts_with("CARGO_LLVM_COV"))
                .then_some((name, value))
        })
        .collect();
    variables.sort();
    variables
}
