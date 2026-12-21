//! Shared `viz-mock-acp` fixture helpers and coverage environment forwarding.

use std::{collections::BTreeMap, path::PathBuf};

use crate::config::{HarnessConfig, NamedHarness};

const BINARY_NAME: &str = "viz-mock-acp";

/// Absolute path to the deterministic `viz-mock-acp` fixture binary.
///
/// # Panics
///
/// Panics with an actionable error when `VIZ_MOCK_ACP_BIN` is set but
/// missing, or when the binary has not been built beside the current test
/// executable.
#[must_use]
pub fn mock_acp_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("VIZ_MOCK_ACP_BIN").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        let canonical = path.canonicalize();
        assert!(
            canonical.as_ref().is_ok_and(|resolved| resolved.is_file()),
            "VIZ_MOCK_ACP_BIN points to missing file {} ({:?}); run \
             `cargo build --package viz-mock-acp --bin viz-mock-acp` or fix VIZ_MOCK_ACP_BIN",
            path.display(),
            canonical.as_ref().err(),
        );
        return canonical.expect("checked above");
    }
    let executable = std::env::current_exe().expect("locate current executable");
    let executable = executable.canonicalize().unwrap_or(executable);
    let mut candidates = Vec::new();
    if let Some(dir) = executable.parent() {
        candidates.push(dir.join(BINARY_NAME));
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join(BINARY_NAME));
        }
    }
    let found = candidates.iter().find(|candidate| candidate.is_file());
    assert!(
        found.is_some(),
        "cannot locate `{BINARY_NAME}` beside {} (checked {}); run \
         `cargo build --package viz-mock-acp --bin viz-mock-acp` or set VIZ_MOCK_ACP_BIN",
        executable.display(),
        candidates
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    found.expect("candidate was just checked").clone()
}

/// Builds a `[server.harnesses.<id>]` entry running `viz-mock-acp`.
///
/// Coverage environment is passed through `env NAME=VALUE` arguments because
/// the server clears inherited harness environments; without coverage
/// instrumentation the binary is invoked directly.
#[must_use]
pub fn mock_acp_harness(id: &str, name: &str, extra_args: &[&str]) -> NamedHarness {
    let binary = mock_acp_binary().to_string_lossy().into_owned();
    let coverage = coverage_env();
    let (command, args) = if coverage.is_empty() {
        (
            binary,
            extra_args.iter().map(|arg| (*arg).to_owned()).collect(),
        )
    } else {
        let mut args = coverage
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>();
        args.push(binary);
        args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
        ("env".to_owned(), args)
    };
    NamedHarness::new(
        id,
        HarnessConfig {
            name: Some(name.to_owned()),
            command,
            args,
            env: BTreeMap::new(),
            idle_timeout_secs: None,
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
