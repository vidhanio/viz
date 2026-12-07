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

impl VerifyArgs {
    fn parse(args: &[String]) -> Result<Self, String> {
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
        Ok(Self { packages, smoke })
    }
}

/// The repository checkout every verification command runs in.
struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// Locates the checkout from xtask's manifest directory.
    fn new() -> Self {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or(manifest_dir);
        Self { root }
    }

    /// Runs every verification step, stopping at the first failure.
    fn verify(&self, args: &VerifyArgs) -> ExitCode {
        let strict_packages: Vec<String> = if args.packages.is_empty() {
            RATCHETED_CRATES
                .iter()
                .map(|name| (*name).to_owned())
                .collect()
        } else {
            args.packages.clone()
        };

        if !self.run_step("treefmt", "treefmt", &["--fail-on-change"], &[]) {
            return ExitCode::FAILURE;
        }
        if !self.run_strict_clippy(&strict_packages) {
            return ExitCode::FAILURE;
        }
        if !self.run_step(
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
        if !self.run_tests(&strict_packages, args.smoke) {
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    fn run_strict_clippy(&self, packages: &[String]) -> bool {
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
        let strict_dir = self.root.join("scripts/strict");
        let refs: Vec<&str> = cmd_args.iter().map(String::as_str).collect();
        let env_val = strict_dir.to_string_lossy();
        self.run_step(
            "strict clippy",
            "cargo",
            &refs,
            &[("CLIPPY_CONF_DIR", env_val.as_ref())],
        )
    }

    fn run_tests(&self, packages: &[String], smoke: bool) -> bool {
        let test_runner: &[&str] = if has_nextest() {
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
        if !self.run_step("arch invariants", "cargo", &arch_args, &[]) {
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
            if !self.run_step("crate tests", "cargo", &args, &[]) {
                return false;
            }
        }

        if smoke {
            let mut smoke_args = test_runner.to_vec();
            smoke_args.extend(["-p", "viz", "--no-default-features", "--test", "acp_smoke"]);
            if !self.run_step("acp_smoke", "cargo", &smoke_args, &[]) {
                return false;
            }
        }
        true
    }

    fn run_step(
        &self,
        label: &str,
        program: &str,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> bool {
        eprintln!("==> {label}");
        let mut cmd = Command::new(program);
        cmd.current_dir(&self.root).args(args);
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
}

/// Whether the nextest runner is installed; plain `cargo test` is the fallback.
fn has_nextest() -> bool {
    Command::new("cargo")
        .args(["nextest", "--version"])
        .output()
        .is_ok_and(|out| out.status.success())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("verify") => match VerifyArgs::parse(&args[1..]) {
            Ok(parsed) => Workspace::new().verify(&parsed),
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
