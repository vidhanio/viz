//! Workspace verification entrypoint (`cargo xtask verify`).

use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

/// Crates that must always pass the full strict Clippy ratchet.
///
/// Once the remaining workspace crates (`viz-client`, `viz-server`,
/// `viz-desktop`, `viz`) finish simplification, promote these lints directly
/// into `[workspace.lints]` and delete the per-crate ratchet list.
const RATCHETED_CRATES: &[&str] = &[
    "viz-acp",
    "viz-config",
    "viz-draft-markdown",
    "viz-git",
    "viz-protocol",
    "viz-rpc",
    "viz-tui",
    "xtask",
];

const STRICT_LINTS: &[&str] = &[
    "allow_attributes",
    "wildcard_enum_match_arm",
    "let_underscore_must_use",
    "map_err_ignore",
    "unwrap_used",
    "unwrap_in_result",
    "panic",
    "unreachable",
    "multiple_inherent_impl",
    "partial_pub_fields",
    "rest_pat_in_fully_bound_structs",
    "empty_structs_with_brackets",
    "empty_enum_variants_with_brackets",
    "renamed_function_params",
    "clone_on_ref_ptr",
    "verbose_file_reads",
    "excessive_nesting",
    "min_ident_chars",
    "many_single_char_names",
    "items_after_statements",
    "manual_let_else",
];

struct VerifyArgs {
    packages: Vec<String>,
    smoke: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("verify") => match parse_verify(&args[1..]) {
            Ok(parsed) => run_verify(&parsed),
            Err(message) => {
                eprintln!("error: {message}\n{}", usage());
                ExitCode::FAILURE
            }
        },
        Some("--help" | "-h" | "help") | None => {
            println!("{}", usage());
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("error: unknown xtask subcommand `{other}`\n{}", usage());
            ExitCode::FAILURE
        }
    }
}

const fn usage() -> &'static str {
    "Usage: cargo xtask verify [-p <crate> ...] [--smoke]\n\n\
     Runs treefmt, strict Clippy on ratcheted (or specified) crates, workspace Clippy,\n\
     architectural invariant tests (tests/arch.rs), and crate tests."
}

fn parse_verify(args: &[String]) -> Result<VerifyArgs, String> {
    let mut packages = Vec::new();
    let mut smoke = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-p" | "--package" => {
                let Some(name) = args.get(index + 1) else {
                    return Err("expected crate name after -p/--package".to_owned());
                };
                packages.push(name.clone());
                index += 2;
            }
            "--smoke" => {
                smoke = true;
                index += 1;
            }
            flag => return Err(format!("unknown option `{flag}`")),
        }
    }
    Ok(VerifyArgs { packages, smoke })
}

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

fn run_verify(args: &VerifyArgs) -> ExitCode {
    let root = workspace_root();
    let strict_packages: Vec<String> = if args.packages.is_empty() {
        RATCHETED_CRATES
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    } else {
        args.packages.clone()
    };

    if !run_step(&root, "treefmt", "treefmt", &["--fail-on-change"], &[]) {
        return ExitCode::FAILURE;
    }
    if !run_strict_clippy(&root, &strict_packages) {
        return ExitCode::FAILURE;
    }
    if !run_step(
        &root,
        "workspace clippy",
        "cargo",
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
        &[],
    ) {
        return ExitCode::FAILURE;
    }
    if !run_tests(&root, &strict_packages, args.smoke) {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run_strict_clippy(root: &Path, packages: &[String]) -> bool {
    let mut cmd_args: Vec<String> = vec!["clippy".to_owned()];
    for package in packages {
        cmd_args.push("-p".to_owned());
        cmd_args.push(package.clone());
    }
    cmd_args.extend([
        "--no-deps".to_owned(),
        "--all-targets".to_owned(),
        "--".to_owned(),
        "-D".to_owned(),
        "warnings".to_owned(),
        "-D".to_owned(),
        "unused_qualifications".to_owned(),
    ]);
    for lint in STRICT_LINTS {
        cmd_args.push("-D".to_owned());
        cmd_args.push(format!("clippy::{lint}"));
    }
    let strict_dir = root.join("scripts/strict");
    let refs: Vec<&str> = cmd_args.iter().map(String::as_str).collect();
    let env_val = strict_dir.to_string_lossy();
    run_step(
        root,
        "strict clippy",
        "cargo",
        &refs,
        &[("CLIPPY_CONF_DIR", env_val.as_ref())],
    )
}

fn run_tests(root: &Path, packages: &[String], smoke: bool) -> bool {
    let has_nextest = Command::new("cargo")
        .args(["nextest", "--version"])
        .output()
        .is_ok_and(|out| out.status.success());

    let test_runner: &[&str] = if has_nextest {
        &[
            "nextest",
            "run",
            "--no-fail-fast",
            "--status-level",
            "pass",
            "--failure-output",
            "immediate",
        ]
    } else {
        &["test"]
    };

    let mut arch_args = test_runner.to_vec();
    arch_args.extend(["-p", "viz", "--no-default-features", "--test", "arch"]);
    if !run_step(root, "arch invariants", "cargo", &arch_args, &[]) {
        return false;
    }

    let test_packages: Vec<&str> = packages
        .iter()
        .map(String::as_str)
        .filter(|name| *name != "xtask")
        .collect();
    if !test_packages.is_empty() {
        let mut args = test_runner.to_vec();
        for package in &test_packages {
            args.push("-p");
            args.push(package);
        }
        if !run_step(root, "crate tests", "cargo", &args, &[]) {
            return false;
        }
    }

    if smoke {
        let mut smoke_args = test_runner.to_vec();
        smoke_args.extend(["-p", "viz", "--no-default-features", "--test", "acp_smoke"]);
        if !run_step(root, "acp_smoke", "cargo", &smoke_args, &[]) {
            return false;
        }
    }
    true
}

fn run_step(
    root: &Path,
    label: &str,
    program: &str,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> bool {
    eprintln!("==> {label}");
    let mut cmd = Command::new(program);
    cmd.current_dir(root).args(args);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    match cmd.status() {
        Ok(status) if status.success() => true,
        Ok(status) => {
            eprintln!("FAILED: {label} (exit {status})");
            false
        }
        Err(error) => {
            eprintln!("FAILED: {label}: could not run `{program}`: {error}");
            false
        }
    }
}
