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
    daemon::{DaemonProcess, probe_hello},
    fixture::{coverage_env, mock_acp_binary, mock_acp_harness},
    process::{
        ProcessIdentity, SignalGuard, TerminationSignal, current_uid, group_alive, process_alive,
        process_start_time, signal_process, stop_process,
    },
    sandbox::{SandboxDir, is_reserved_env, path_with_viz},
};
