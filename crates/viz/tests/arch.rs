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
/// constructors, unchecked macros, `raw_sql`, `QueryBuilder`, and their
/// whitespace/import aliases are rejected by a token scan with no escape hatch.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the self-check matrix covers imports, runtime constructors, and unchecked file macros"
)]
fn sqlx_queries_are_compile_time_checked() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("crates/viz-server/src"), &mut files);
    let mut violations = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path).expect("read source file");
        let rel = path.strip_prefix(&root).unwrap_or(&path);
        for (line, token) in sqlx_query_violations(&content) {
            violations.push(format!("{}:{line}: {token}", rel.display()));
        }
    }
    assert!(
        violations.is_empty(),
        "unchecked SQLx queries found in viz-server/src:\n{}",
        violations.join("\n")
    );

    let rejected = [
        "sqlx::query(\"x\")",
        "sqlx::query_as::<_, Row>(\"x\")",
        "sqlx::query_scalar(\"x\")",
        "sqlx::query_scalar::<_, i64>(\"x\")",
        "sqlx\n::\nquery\n(\"x\")",
        "sqlx :: query (\"x\")",
        "sqlx::query_unchecked!(\"x\")",
        "sqlx::query_as_unchecked!(\"x\")",
        "sqlx::query_scalar_unchecked!(\"x\")",
        "sqlx::query_file_unchecked!(\"x\")",
        "sqlx::query_file_as_unchecked!(\"x\")",
        "sqlx::query_file_scalar!(\"x\")",
        "sqlx::query_file_scalar_unchecked!(\"x\")",
        "use sqlx::{query_file_unchecked};",
        "use sqlx::{query_file_as_unchecked};",
        "use sqlx::{query_file_scalar};",
        "use sqlx::{query_file_scalar_unchecked};",
        "use sqlx::{query_file_unchecked}; query_file_unchecked!(\"x\")",
        "use sqlx::{query_file_as_unchecked}; query_file_as_unchecked!(\"x\")",
        "use sqlx::{query_file_scalar}; query_file_scalar!(\"x\")",
        "use sqlx::{query_file_scalar_unchecked}; query_file_scalar_unchecked!(\"x\")",
        "sqlx::raw_sql(\"x\")",
        "sqlx::QueryBuilder::new(\"x\")",
        "sqlx::query_with(\"x\", vec![])",
        "sqlx::query_as_with(\"x\", vec![])",
        "sqlx::query_scalar_with(\"x\", vec![])",
        "use sqlx::query;",
        "use sqlx::{query_as, QueryBuilder};",
        "query(\"x\")",
        "query_as!(\"x\")",
        "query_scalar(\"x\")",
        "// sqlx: dynamic because test\nsqlx::query(\"x\")",
    ];
    for source in rejected {
        assert!(
            !sqlx_query_violations(source).is_empty(),
            "SQLx guard missed forbidden form: {source}"
        );
    }
    for source in [
        "sqlx::query_as!(Row, \"SELECT 1\")",
        "sqlx::query_scalar!(r#\"SELECT 1\"#)",
        "sqlx::query!(\"UPDATE t SET x = 1\")",
        "sqlx::migrate!(\"./migrations\")",
        "use sqlx::{SqliteConnection, sqlite::SqlitePool};",
        "use sqlx::{Error, Result, SqliteConnection, sqlite::{SqlitePool, SqliteJournalMode}};",
        "let query = \"select\"; search(query);",
        "let result: sqlx::Result<()> = Ok(());",
    ] {
        assert!(
            sqlx_query_violations(source).is_empty(),
            "SQLx guard rejected allowed form: {source}"
        );
    }
}

#[expect(
    clippy::too_many_lines,
    clippy::excessive_nesting,
    reason = "one token scan checks every forbidden SQLx import, runtime, and macro form"
)]
fn sqlx_query_violations(source: &str) -> Vec<(usize, String)> {
    let tokens = code_tokens(source);
    let mut violations = Vec::new();
    let mut skip_until = 0;
    for (index, (token, line)) in tokens.iter().enumerate() {
        if index < skip_until {
            continue;
        }
        if token == "use" {
            let end = tokens[index..]
                .iter()
                .position(|(token, _)| token == ";")
                .map_or(tokens.len(), |offset| index + offset);
            skip_until = end + 1;
            if tokens[index..end].iter().any(|(token, _)| token == "sqlx") {
                for (identifier, line) in &tokens[index..end] {
                    if !identifier
                        .chars()
                        .next()
                        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                    {
                        continue;
                    }
                    let allowed = matches!(
                        identifier.as_str(),
                        "use"
                            | "sqlx"
                            | "as"
                            | "self"
                            | "Error"
                            | "Result"
                            | "MigrateError"
                            | "migrate"
                            | "sqlite"
                            | "SqliteConnection"
                            | "SqlitePool"
                            | "SqliteConnectOptions"
                            | "SqliteJournalMode"
                            | "SqlitePoolOptions"
                            | "SqliteSynchronous"
                            | "Connection"
                            | "Executor"
                            | "Row"
                            | "FromRow"
                            | "Type"
                            | "Encode"
                            | "Decode"
                    );
                    if !allowed {
                        violations.push((*line, format!("forbidden SQLx import {identifier}")));
                    }
                }
            }
            continue;
        }
        let banned = matches!(
            token.as_str(),
            "raw_sql"
                | "QueryBuilder"
                | "query_with"
                | "query_as_with"
                | "query_scalar_with"
                | "query_unchecked"
                | "query_as_unchecked"
                | "query_scalar_unchecked"
                | "query_file"
                | "query_file_as"
                | "query_file_unchecked"
                | "query_file_as_unchecked"
                | "query_file_scalar"
                | "query_file_scalar_unchecked"
        );
        if banned {
            violations.push((*line, token.clone()));
            continue;
        }
        if token == "sqlx"
            && tokens
                .get(index + 1)
                .is_some_and(|(token, _)| token == "::")
            && let Some((identifier, line)) = tokens.get(index + 2)
            && identifier != "{"
        {
            let query_macro = matches!(identifier.as_str(), "query" | "query_as" | "query_scalar");
            let allowed = matches!(
                identifier.as_str(),
                "Error"
                    | "Result"
                    | "migrate"
                    | "sqlite"
                    | "SqliteConnection"
                    | "SqlitePool"
                    | "SqliteConnectOptions"
                    | "SqliteJournalMode"
                    | "SqlitePoolOptions"
                    | "SqliteSynchronous"
            );
            if query_macro {
                if tokens.get(index + 3).map(|(token, _)| token.as_str()) != Some("!") {
                    violations.push((*line, format!("unchecked sqlx::{identifier}")));
                }
            } else if !allowed {
                violations.push((*line, format!("forbidden sqlx::{identifier}")));
            }
            continue;
        }
        if matches!(token.as_str(), "query" | "query_as" | "query_scalar") {
            let qualified =
                index >= 2 && tokens[index - 2].0 == "sqlx" && tokens[index - 1].0 == "::";
            if qualified {
                continue;
            }
            let previous_is_dot = index > 0 && tokens[index - 1].0 == ".";
            let previous_is_fn = index > 0 && tokens[index - 1].0 == "fn";
            let call_like = tokens
                .get(index + 1)
                .is_some_and(|(next, _)| matches!(next.as_str(), "(" | "!" | "::"));
            if !previous_is_dot && !previous_is_fn && call_like {
                violations.push((*line, format!("unchecked {token}")));
            }
        }
    }
    violations
}

#[expect(
    clippy::too_many_lines,
    clippy::excessive_nesting,
    reason = "one lexical scanner skips comments, strings, and raw strings"
)]
fn code_tokens(source: &str) -> Vec<(String, usize)> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut line = 1;
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current == '\n' {
            line += 1;
            index += 1;
            continue;
        }
        if current.is_whitespace() {
            index += 1;
            continue;
        }
        if current == '/' && chars.get(index + 1) == Some(&'/') {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if current == '/' && chars.get(index + 1) == Some(&'*') {
            index += 2;
            while index < chars.len()
                && !(chars[index] == '*' && chars.get(index + 1) == Some(&'/'))
            {
                if chars[index] == '\n' {
                    line += 1;
                }
                index += 1;
            }
            index += 2;
            continue;
        }
        if current == 'r' {
            let mut hashes = 0;
            let mut probe = index + 1;
            while chars.get(probe) == Some(&'#') {
                hashes += 1;
                probe += 1;
            }
            if chars.get(probe) == Some(&'"') {
                index = probe + 1;
                loop {
                    if index >= chars.len() {
                        break;
                    }
                    if chars[index] == '\n' {
                        line += 1;
                    }
                    if chars[index] == '"'
                        && (0..hashes).all(|offset| chars.get(index + 1 + offset) == Some(&'#'))
                    {
                        index += hashes + 1;
                        break;
                    }
                    index += 1;
                }
                continue;
            }
        }
        if current == '"' {
            index += 1;
            while index < chars.len() {
                let character = chars[index];
                if character == '\\' {
                    index += 2;
                    continue;
                }
                if character == '\n' {
                    line += 1;
                }
                index += 1;
                if character == '"' {
                    break;
                }
            }
            continue;
        }
        if current == '\'' {
            let mut probe = index + 1;
            if chars.get(probe) == Some(&'\\') {
                probe += 2;
            } else {
                probe += 1;
            }
            if chars.get(probe) == Some(&'\'') {
                index = probe + 1;
                continue;
            }
            index += 1;
            continue;
        }
        if current.is_ascii_digit() {
            while index < chars.len()
                && (chars[index].is_ascii_alphanumeric() || chars[index] == '_')
            {
                index += 1;
            }
            continue;
        }
        if current.is_ascii_alphabetic() || current == '_' {
            let start = index;
            while index < chars.len()
                && (chars[index].is_ascii_alphanumeric() || chars[index] == '_')
            {
                index += 1;
            }
            tokens.push((chars[start..index].iter().collect(), line));
            continue;
        }
        if current == ':' && chars.get(index + 1) == Some(&':') {
            tokens.push(("::".to_owned(), line));
            index += 2;
            continue;
        }
        tokens.push((current.to_string(), line));
        index += 1;
    }
    tokens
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
