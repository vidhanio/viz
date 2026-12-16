//! Mechanical architectural invariant tests for the `viz` workspace.
//!
//! Enforces the boundaries and design rules declared in `AGENTS.md` in
//! milliseconds under `cargo test` so agents self-correct before code review.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::Value;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/viz sits two levels below workspace root")
        .to_path_buf()
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if matches!(name, "target" | ".git") {
                continue;
            }
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

struct Dependencies {
    workspace: BTreeSet<String>,
    normal: BTreeMap<String, BTreeSet<String>>,
}

impl Dependencies {
    fn load() -> Self {
        let root = workspace_root();
        let output = Command::new("cargo")
            .current_dir(&root)
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .output()
            .expect("run cargo metadata");
        assert!(
            output.status.success(),
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let metadata: Value = serde_json::from_slice(&output.stdout).expect("parse cargo metadata");
        let packages = metadata["packages"].as_array().expect("packages array");
        let workspace: BTreeSet<String> = packages
            .iter()
            .filter_map(|package| package["name"].as_str().map(str::to_owned))
            .collect();
        let mut normal = BTreeMap::new();
        for package in packages {
            let name = package["name"].as_str().expect("package name").to_owned();
            let deps = package["dependencies"]
                .as_array()
                .expect("dependencies array")
                .iter()
                .filter(|dependency| dependency["kind"].is_null())
                .filter_map(|dependency| dependency["name"].as_str())
                .map(str::to_owned)
                .collect();
            normal.insert(name, deps);
        }
        Self { workspace, normal }
    }

    fn internal(&self, package: &str) -> BTreeSet<String> {
        self.normal
            .get(package)
            .into_iter()
            .flatten()
            .filter(|dependency| self.workspace.contains(*dependency))
            .cloned()
            .collect()
    }
}

/// Checks crate dependency boundaries declared in `AGENTS.md`.
#[test]
fn crate_dependency_dag_matches_architecture() {
    let dependencies = Dependencies::load();
    let rules: &[(&str, &[&str])] = &[
        // Leaf crates must not depend on any other workspace crate.
        ("viz-protocol", &[]),
        ("viz-config", &[]),
        ("viz-git", &[]),
        // Dependents limited to the shared leaf crates.
        ("viz-acp", &["viz-protocol", "viz-config"]),
    ];
    for (crate_name, allowed) in rules {
        let actual = dependencies.internal(crate_name);
        let allowed: BTreeSet<String> = allowed.iter().map(|name| (*name).to_owned()).collect();
        let forbidden: Vec<&String> = actual.difference(&allowed).collect();
        assert!(
            forbidden.is_empty(),
            "{crate_name} has forbidden internal dependencies: {forbidden:?} (allowed: {allowed:?})"
        );
    }

    let forbidden_edges: &[(&str, &[&str])] = &[
        (
            "viz-rpc",
            &["viz-client", "viz-server", "viz-desktop", "viz-tui", "viz"],
        ),
        ("viz-server", &["viz-client", "viz-desktop", "viz-tui"]),
        ("viz-client", &["viz-server", "viz-desktop", "viz-tui"]),
        ("viz-desktop", &["viz-server", "viz-tui"]),
        ("viz-tui", &["viz-server", "viz-desktop"]),
    ];
    for (crate_name, forbidden) in forbidden_edges {
        let actual = dependencies.internal(crate_name);
        for bad in *forbidden {
            assert!(
                !actual.contains(*bad),
                "layering violation: {crate_name} must not depend on {bad}"
            );
        }
    }

    for (package, deps) in &dependencies.normal {
        assert!(
            !deps.contains("postcard"),
            "{package} must not add a postcard dependency; v5 framing is length-prefixed JSON"
        );
        if package != "viz-server" {
            assert!(
                !deps.contains("sqlx"),
                "{package} must not depend on sqlx; only viz-server owns SQLite"
            );
        }
    }
}

/// The server library exposes only the daemon lifecycle surface; internal
/// modules stay private so tests drive the real binary or socket.
#[test]
fn viz_server_lib_exports_only_daemon_surface() {
    let content = fs::read_to_string(workspace_root().join("crates/viz-server/src/lib.rs"))
        .expect("read viz-server lib.rs");
    let public_lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("pub"))
        .collect();
    assert_eq!(
        public_lines,
        vec!["pub use crate::server::{ServeError, Server, serve};"],
        "viz-server lib.rs must only re-export the daemon surface"
    );
    assert!(
        !content
            .lines()
            .any(|line| line.trim().starts_with("pub mod")),
        "viz-server modules must not be public"
    );
}

/// Design Rule 2: live state has one owning task, never `Arc<Mutex<_>>` or
/// `Arc<RwLock<_>>`.
#[test]
fn no_shared_mutex_or_rwlock_in_crates() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("crates"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        if path.ends_with("tests/arch.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read source file");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if contains_shared_lock(line) {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                violations.push(format!("{}:{}: {}", rel.display(), line_no + 1, trimmed));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Design Rule 2 violation (shared Arc<Mutex/RwLock> found):\n{}",
        violations.join("\n")
    );
}

fn contains_shared_lock(line: &str) -> bool {
    let Some(start) = line.find("Arc<") else {
        return false;
    };
    let rest = &line[start + 4..];
    rest.contains("Mutex<") || rest.contains("RwLock<")
}

/// Server SQLite statements must be checked at compile time. Runtime query
/// constructors are only allowed for genuinely dynamic SQL with an explicit
/// rationale comment on the preceding line.
#[test]
fn sqlx_queries_are_compile_time_checked() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("crates/viz-server/src"), &mut files);
    let forbidden = [
        "sqlx::query(",
        "sqlx::query::<",
        "sqlx::query_as(",
        "sqlx::query_as::<",
        "sqlx::query_scalar(",
        "sqlx::query_scalar::<",
        "sqlx::query_unchecked!",
        "sqlx::query_as_unchecked!",
        "sqlx::query_scalar_unchecked!",
    ];
    let mut violations = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path).expect("read source file");
        let lines: Vec<&str> = content.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if !forbidden.iter().any(|pattern| line.contains(pattern)) {
                continue;
            }
            let previous = index
                .checked_sub(1)
                .and_then(|previous| lines.get(previous))
                .map_or("", |line| line.trim());
            if !previous.starts_with("// sqlx: dynamic because ") {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                violations.push(format!("{}:{}: {}", rel.display(), index + 1, trimmed));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "unchecked SQLx queries found in viz-server/src:\n{}",
        violations.join("\n")
    );
}

/// Anti-golf invariant: never disable rustfmt with `#[rustfmt::skip]`.
#[test]
fn no_rustfmt_skip_in_crates() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("crates"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        if path.ends_with("tests/arch.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read source file");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if line.contains("rustfmt::skip") {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                violations.push(format!("{}:{}: {}", rel.display(), line_no + 1, trimmed));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Anti-golf violation (#[rustfmt::skip] found):\n{}",
        violations.join("\n")
    );
}

/// A `CHECK` that compares a nullable column with `=` passes when the column
/// is NULL: the comparison is NULL, not false, and SQLite only rejects false.
/// Nullable columns are compared with `IS`.
#[test]
fn checks_compare_nullable_columns_with_is() {
    let schema =
        fs::read_to_string(workspace_root().join("crates/viz-server/migrations/0001_schema.sql"))
            .expect("read the schema");
    let mut violations = Vec::new();
    for table in schema.split("CREATE TABLE ").skip(1) {
        let body = table.split(") STRICT;").next().unwrap_or(table);
        let nullable: Vec<&str> = body
            .lines()
            .filter(|line| !line.contains("NOT NULL") && !line.contains("PRIMARY KEY"))
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let column = words.next()?;
                let kind = words.next()?.trim_end_matches(',');
                matches!(kind, "TEXT" | "INTEGER" | "BLOB" | "REAL" | "ANY").then_some(column)
            })
            .collect();
        for line in body.lines().filter(|line| line.contains("CHECK (")) {
            let compared = nullable.iter().any(|column| {
                ["=", "!=", "<>"].iter().any(|operator| {
                    line.contains(&format!(" {column} {operator} "))
                        || line.contains(&format!("({column} {operator} "))
                })
            });
            if compared {
                violations.push(line.trim().to_owned());
            }
        }
    }
    assert!(
        violations.is_empty(),
        "a CHECK compares a nullable column with `=`; use `IS`:\n{}",
        violations.join("\n")
    );
}

/// Every workspace crate inherits `[lints] workspace = true`.
#[test]
fn every_crate_uses_workspace_lints() {
    let entries = fs::read_dir(workspace_root().join("crates")).expect("read crates/");
    let mut missing = Vec::new();
    for entry in entries.flatten() {
        let manifest = entry.path().join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = fs::read_to_string(&manifest).expect("read crate Cargo.toml");
        if !text.contains("[lints]") || !text.contains("workspace = true") {
            missing.push(manifest.display().to_string());
        }
    }
    assert!(
        missing.is_empty(),
        "crates missing `[lints] workspace = true`: {missing:?}"
    );
}

/// Never keep backwards-compatibility `#[serde(alias = ...)]` shims.
#[test]
fn no_serde_alias_shims() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("crates"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        if path.ends_with("tests/arch.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read source file");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.contains("alias =") && trimmed.contains("serde") {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                violations.push(format!("{}:{}: {}", rel.display(), line_no + 1, trimmed));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Backwards-compatibility serde alias shim found:\n{}",
        violations.join("\n")
    );
}

/// SQLite invariant: every non-virtual table in `migrations/` is `STRICT`.
#[test]
fn all_sqlite_tables_are_strict() {
    let root = workspace_root();
    let mut violations = Vec::new();
    for entry in fs::read_dir(root.join("crates")).expect("read crates/") {
        let migrations = entry.expect("crate dir").path().join("migrations");
        if !migrations.is_dir() {
            continue;
        }
        for sql in fs::read_dir(&migrations).expect("read migrations") {
            let path = sql.expect("migration file").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("sql") {
                continue;
            }
            let content: String = fs::read_to_string(&path)
                .expect("read sql migration")
                .lines()
                .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
                .collect::<Vec<_>>()
                .join("\n");
            for statement in content.split("CREATE TABLE ").skip(1) {
                let header = statement.lines().next().unwrap_or("").trim();
                let closing = statement.split(';').next().unwrap_or("");
                let tail = closing.rsplit(')').next().unwrap_or("");
                if !tail.contains("STRICT") {
                    let rel = path.strip_prefix(&root).unwrap_or(&path);
                    violations.push(format!("{}: CREATE TABLE {header}", rel.display()));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Non-STRICT SQLite table(s) found:\n{}",
        violations.join("\n")
    );
}

/// Testing invariant: never add unit tests (`#[cfg(test)]`, `#[test]`,
/// `#[tokio::test]`) inside `src/`. Test E2E black-box in `crates/viz/tests/`
/// or via public-API integration tests in `crates/<lib>/tests/`.
#[test]
fn no_unit_tests_in_src() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("crates"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(&root).unwrap_or(&path);
        let rel_str = rel.to_string_lossy();
        if !rel_str.contains("/src/") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read source file");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.starts_with("#[cfg(test)]")
                || trimmed.starts_with("#[cfg(all(test,")
                || trimmed.starts_with("#[test]")
                || trimmed.starts_with("#[test(")
                || trimmed.starts_with("#[tokio::test]")
                || trimmed.starts_with("#[tokio::test(")
            {
                violations.push(format!("{}:{}: {}", rel.display(), line_no + 1, trimmed));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Unit test found under src/ (move to tests/ or E2E, or delete):\n{}",
        violations.join("\n")
    );
}

/// A fullscreen TUI must never write debug output directly to the terminal.
#[test]
fn no_debug_output_macros_in_viz_tui_sources() {
    let root = workspace_root().join("crates/viz-tui/src");
    let mut files = Vec::new();
    collect_rust_files(&root, &mut files);

    let mut violations = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path).expect("read source file");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if ["eprintln!(", "println!(", "dbg!("]
                .iter()
                .any(|macro_name| line.contains(macro_name))
            {
                let rel = path.strip_prefix(workspace_root()).unwrap_or(&path);
                violations.push(format!("{}:{}: {}", rel.display(), line_no + 1, trimmed));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "debug output macro in viz-tui source:\n{}",
        violations.join("\n")
    );
}
