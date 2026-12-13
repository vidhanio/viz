//! Workspace verification entrypoint (`cargo xtask verify`).

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

/// The disposable database the `sqlx` macros inspect while compiling.
const DATABASE_PATH: &str = "target/sqlx-check.sqlite3";
const MIGRATIONS_DIR: &str = "crates/viz-server/migrations";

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
        let database_url = match self.prepare_database() {
            Ok(url) => url,
            Err(error) => {
                eprintln!("FAILED: sqlite database setup: {error}");
                return ExitCode::FAILURE;
            }
        };
        let database_env = [("DATABASE_URL", database_url.as_str())];

        if !self.run_step("treefmt", "treefmt", &["--fail-on-change"], &database_env) {
            return ExitCode::FAILURE;
        }
        if !self.run_clippy(&args.packages, &database_env) {
            return ExitCode::FAILURE;
        }
        if !self.run_unused_deps(&database_env) {
            return ExitCode::FAILURE;
        }
        if !self.run_tests(&args.packages, args.smoke, &database_env) {
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    fn run_clippy(&self, packages: &[String], extra_env: &[(&str, &str)]) -> bool {
        let mut cmd_args: Vec<&str> = vec!["clippy"];
        if packages.is_empty() {
            cmd_args.push("--workspace");
        } else {
            for package in packages {
                cmd_args.push("-p");
                cmd_args.push(package.as_str());
            }
        }
        cmd_args.extend(["--all-targets", "--no-deps", "--", "-D", "warnings"]);
        if !self.run_step("clippy", "cargo", &cmd_args, extra_env) {
            return false;
        }
        // The headless build compiles `viz` without the desktop and TUI
        // features, so its feature-gated code only shows up here.
        if packages.is_empty() || packages.iter().any(|package| package == "viz") {
            return self.run_step(
                "headless clippy",
                "cargo",
                &[
                    "clippy",
                    "--locked",
                    "-p",
                    "viz",
                    "--no-default-features",
                    "--all-targets",
                    "--no-deps",
                    "--",
                    "-D",
                    "warnings",
                ],
                extra_env,
            );
        }
        true
    }

    /// Checks library targets across the workspace and the two binary-only
    /// crates, `viz` and `xtask`, which `--lib` skips.
    fn run_unused_deps(&self, extra_env: &[(&str, &str)]) -> bool {
        let lint = [
            "--no-deps",
            "--",
            "-D",
            "unused_crate_dependencies",
            "-A",
            "unfulfilled_lint_expectations",
        ];
        let targets: [&[&str]; 2] = [
            &["clippy", "--workspace", "--lib"],
            &["clippy", "-p", "viz", "-p", "xtask", "--bins"],
        ];
        for target in targets {
            let mut args = target.to_vec();
            args.extend(lint);
            if !self.run_step("unused crate dependencies", "cargo", &args, extra_env) {
                return false;
            }
        }
        true
    }

    /// Recreates the disposable database the `sqlx` macros inspect.
    ///
    /// The database is deleted first: an applied migration's checksum changes
    /// whenever the squashed schema is edited, and reusing the old file would
    /// make every subsequent compile fail with a checksum mismatch.
    ///
    /// # Errors
    ///
    /// Returns a message when the target directory cannot be created, or when
    /// either `sqlx` command cannot be spawned or exits unsuccessfully.
    fn prepare_database(&self) -> Result<String, String> {
        let target = self.root.join("target");
        fs::create_dir_all(&target)
            .map_err(|error| format!("creating `{}`: {error}", target.display()))?;
        let database = self.root.join(DATABASE_PATH);
        for suffix in ["", "-shm", "-wal"] {
            let path = PathBuf::from(format!("{}{suffix}", database.display()));
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("removing `{}`: {error}", path.display())),
            }
        }
        let database_url = format!("sqlite:{}", database.display());
        let extra_env = [("DATABASE_URL", database_url.as_str())];
        run_sqlx(&self.root, &["database", "create"], &extra_env)?;
        run_sqlx(
            &self.root,
            &["migrate", "run", "--source", MIGRATIONS_DIR],
            &extra_env,
        )?;
        if !self.run_step(
            "client schema",
            "sqlite3",
            &[
                DATABASE_PATH,
                ".read crates/viz-client/migrations/0001_launches.sql",
            ],
            &[],
        ) {
            return Err("loading the client schema".into());
        }
        Ok(database_url)
    }

    fn run_tests(&self, packages: &[String], smoke: bool, extra_env: &[(&str, &str)]) -> bool {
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
        if !self.run_step("arch invariants", "cargo", &arch_args, extra_env) {
            return false;
        }

        let mut test_args = test_runner.to_vec();
        if packages.is_empty() {
            test_args.extend(["--workspace", "--exclude", "xtask"]);
            if !self.run_step("crate tests", "cargo", &test_args, extra_env) {
                return false;
            }
        } else {
            let selected: Vec<&str> = packages
                .iter()
                .map(String::as_str)
                .filter(|name| *name != "xtask")
                .collect();
            if !selected.is_empty() {
                for package in selected {
                    test_args.push("-p");
                    test_args.push(package);
                }
                if !self.run_step("crate tests", "cargo", &test_args, extra_env) {
                    return false;
                }
            }
        }

        if smoke {
            let mut smoke_args = test_runner.to_vec();
            smoke_args.extend(["-p", "viz", "--no-default-features", "--test", "acp_smoke"]);
            if !self.run_step("acp_smoke", "cargo", &smoke_args, extra_env) {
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

/// Runs one `sqlx` subcommand from the workspace root.
///
/// # Errors
///
/// Returns a message when `sqlx` cannot be spawned or exits unsuccessfully.
fn run_sqlx(root: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Result<(), String> {
    let mut command = Command::new("sqlx");
    command.current_dir(root).args(arguments);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let status = command
        .status()
        .map_err(|error| format!("could not run `sqlx {}`: {error}", arguments.join(" ")))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`sqlx {}` exited with {status}",
            arguments.join(" ")
        ))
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
     Runs treefmt, unified workspace Clippy, headless `viz` Clippy,\n\
     unused_crate_dependencies for libraries and binaries, architectural\n\
     invariant tests (tests/arch.rs), and crate tests."
}
