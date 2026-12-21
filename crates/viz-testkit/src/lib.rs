//! Dev-only sandbox, daemon, and fixture helpers for viz tests and `just dev`.
//!
//! This crate is never a normal dependency of any production crate.

mod config;
mod daemon;
mod fixture;
mod process;
mod sandbox;

pub use crate::{
    config::{
        ConfigBuilder, EnvironmentConfig, HarnessConfig, NamedHarness, SandboxConfig, ServerConfig,
    },
    daemon::DaemonProcess,
    fixture::{coverage_env, echo_acp_path, echo_harness},
    process::{current_uid, process_alive, stop_process},
    sandbox::SandboxDir,
};
