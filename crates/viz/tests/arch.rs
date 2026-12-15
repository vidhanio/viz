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
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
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
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "target" | ".git") {
                continue;
            }
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// Each workspace crate's normal dependencies on other workspace crates.
fn internal_dependencies() -> BTreeMap<String, BTreeSet<String>> {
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

    let workspace_names: BTreeSet<String> = packages
        .iter()
        .filter_map(|pkg| pkg["name"].as_str().map(str::to_owned))
        .collect();

    let mut internal_deps: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pkg in packages {
        let name = pkg["name"].as_str().expect("package name").to_owned();
        let deps: BTreeSet<String> = pkg["dependencies"]
            .as_array()
            .expect("dependencies array")
            .iter()
            .filter(|dep| dep["kind"].is_null())
            .filter_map(|dep| dep["name"].as_str())
            .filter(|dep| workspace_names.contains(*dep))
            .map(str::to_owned)
            .collect();
        internal_deps.insert(name, deps);
    }
    internal_deps
}

/// Checks crate dependency boundaries declared in `AGENTS.md`.
#[test]
fn crate_dependency_dag_matches_architecture() {
    let internal_deps = internal_dependencies();
    let rules: &[(&str, &[&str])] = &[
        // Leaf crates must not depend on any other workspace crate.
        ("viz-protocol", &[]),
        ("viz-config", &[]),
        ("viz-git", &[]),
        ("viz-platform", &[]),
        ("viz-draft-markdown", &[]),
        // Protocol-only dependents.
        ("viz-transcript", &["viz-protocol"]),
        ("viz-acp", &["viz-protocol", "viz-config"]),
    ];

    for (crate_name, allowed) in rules {
        let Some(actual) = internal_deps.get(*crate_name) else {
            continue;
        };
        let allowed_set: BTreeSet<String> = allowed.iter().map(|name| (*name).to_owned()).collect();
        let forbidden: Vec<&String> = actual.difference(&allowed_set).collect();
        assert!(
            forbidden.is_empty(),
            "{crate_name} has forbidden internal dependencies: {forbidden:?} (allowed: {allowed:?})"
        );
    }

    // Layering rules: server, client, rpc, and frontends stay separated.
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
        let Some(actual) = internal_deps.get(*crate_name) else {
            continue;
        };
        for bad in *forbidden {
            assert!(
                !actual.contains(*bad),
                "layering violation: {crate_name} must not depend on {bad}"
            );
        }
    }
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

/// Wire types travel as postcard, which is not self-describing: a field left
/// out when serializing shifts every byte after it, so the reader fails or
/// misreads. Every wire field is always written.
#[test]
fn wire_types_write_every_field() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("crates/viz-protocol"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path).expect("read source file");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if !trimmed.starts_with("//") && line.contains("skip_serializing") {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                violations.push(format!("{}:{}: {}", rel.display(), line_no + 1, trimmed));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "postcard cannot read a skipped field:\n{}",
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
                ["=", "!=", "<>"].iter().any(|op| {
                    line.contains(&format!(" {column} {op} "))
                        || line.contains(&format!("({column} {op} "))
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
    let root = workspace_root();
    let entries = fs::read_dir(root.join("crates")).expect("read crates/");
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

/// `AGENTS.md` is the single architectural source of truth; no `docs/` drift.
#[test]
fn no_docs_directory() {
    let root = workspace_root();
    assert!(
        !root.join("docs").exists(),
        "docs/ directory must not exist; keep architectural rules in AGENTS.md"
    );
}

/// Pristine greenfield invariant: never keep backwards-compatibility
/// `#[serde(alias = ...)]` shims.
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
        "Pristine greenfield violation (serde alias shim found):\n{}",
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
                .filter(|line| !line.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n");
            for stmt in content.split("CREATE TABLE ").skip(1) {
                let header = stmt.lines().next().unwrap_or("").trim();
                let closing = stmt.split(';').next().unwrap_or("");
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
        // Temporary W2 carve-out while `viz-server`'s legacy `src/` tests are
        // migrated/dropped in P4; remove once `crates/viz-server/src/` is
        // clean.
        if rel_str.starts_with("crates/viz-server/src/") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read source file");
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if trimmed.starts_with("#[cfg(test)]")
                || trimmed.starts_with("#[test]")
                || trimmed.starts_with("#[tokio::test]")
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
