//! Workspace verification entrypoint (`cargo xtask verify`).

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

/// Crates that must always pass the full strict Clippy ratchet. Workspace
/// crates missing from it get only the default lints.
///
/// Every workspace crate is listed: promoting these lints into
/// `[workspace.lints]` deletes this list and the default pass together.
const RATCHETED_CRATES: &[&str] = &[
    "viz",
    "viz-acp",
    "viz-client",
    "viz-config",
    "viz-desktop",
    "viz-draft-markdown",
    "viz-git",
    "viz-protocol",
    "viz-rpc",
    "viz-server",
    "viz-transcript",
    "viz-tui",
    "xtask",
];

/// The disposable database the `sqlx` macros inspect while compiling.
const DATABASE_PATH: &str = "target/sqlx-check.sqlite3";
const MIGRATIONS_DIR: &str = "crates/viz-server/migrations";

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
    strict_clippy_only: bool,
}

impl VerifyArgs {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut packages = Vec::new();
        let mut smoke = false;
        let mut strict_clippy_only = false;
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
                "--strict-clippy-only" => {
                    strict_clippy_only = true;
                    index += 1;
                }
                flag => return Err(format!("unknown option `{flag}`")),
            }
        }
        Ok(Self {
            packages,
            smoke,
            strict_clippy_only,
        })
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

        if args.strict_clippy_only {
            return if self.run_strict_clippy(&strict_packages, &[]) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }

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
        if !self.run_strict_clippy(&strict_packages, &database_env) {
            return ExitCode::FAILURE;
        }
        if !self.run_workspace_clippy(&strict_packages, &database_env) {
            return ExitCode::FAILURE;
        }
        if !self.run_unused_deps(&database_env) {
            return ExitCode::FAILURE;
        }
        if !self.run_tests(&strict_packages, args.smoke, &database_env) {
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    /// Lints the workspace crates the strict pass skips with the default
    /// lints, and passes when there are none.
    fn run_workspace_clippy(&self, strict_packages: &[String], extra_env: &[(&str, &str)]) -> bool {
        let packages = match self.unratcheted_packages(strict_packages) {
            Ok(packages) => packages,
            Err(error) => {
                eprintln!("FAILED: workspace clippy: {error}");
                return false;
            }
        };
        if packages.is_empty() {
            eprintln!("==> workspace clippy: skipped, every workspace crate is ratcheted");
            return true;
        }
        let mut command = vec!["clippy", "--all-targets", "--no-deps"];
        for package in &packages {
            command.extend(["-p", package.as_str()]);
        }
        command.extend(["--", "-D", "warnings"]);
        self.run_step("workspace clippy", "cargo", &command, extra_env)
    }

    /// Workspace crates in neither the ratchet nor `strict_packages`.
    ///
    /// # Errors
    ///
    /// Returns a message when `cargo tree` cannot list the workspace.
    fn unratcheted_packages(&self, strict_packages: &[String]) -> Result<Vec<String>, String> {
        let output = Command::new("cargo")
            .current_dir(&self.root)
            .args(["tree", "--workspace", "--depth", "0", "--prefix", "none"])
            .args(["--format", "{p}"])
            .output()
            .map_err(|error| format!("could not run `cargo tree`: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "`cargo tree` exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let members = String::from_utf8(output.stdout)
            .map_err(|error| format!("`cargo tree` printed invalid UTF-8: {error}"))?;
        // Each member prints as `name version (path)`, separated by blank
        // lines.
        Ok(members
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|name| !RATCHETED_CRATES.contains(name))
            .filter(|name| !strict_packages.iter().any(|strict| strict == name))
            .map(str::to_owned)
            .collect())
    }

    fn run_unused_deps(&self, extra_env: &[(&str, &str)]) -> bool {
        self.run_step(
            "unused crate dependencies",
            "cargo",
            &[
                "clippy",
                "--workspace",
                "--lib",
                "--no-deps",
                "--",
                "-D",
                "unused_crate_dependencies",
                "-A",
                "unfulfilled_lint_expectations",
            ],
            extra_env,
        )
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
        Ok(database_url)
    }

    fn run_strict_clippy(&self, packages: &[String], extra_env: &[(&str, &str)]) -> bool {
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
        let mut env = extra_env.to_vec();
        env.push(("CLIPPY_CONF_DIR", env_val.as_ref()));
        self.run_step("strict clippy", "cargo", &refs, &env)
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
            if !self.run_step("crate tests", "cargo", &args, extra_env) {
                return false;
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
    "Usage: cargo xtask verify [-p <crate> ...] [--smoke] [--strict-clippy-only]\n\n\
     Runs treefmt, strict Clippy on ratcheted (or specified) crates, workspace Clippy,\n\
     architectural invariant tests (tests/arch.rs), and crate tests.\n\
     --strict-clippy-only runs only the strict Clippy pass."
}
