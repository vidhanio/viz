export SQLX_OFFLINE := "true"

nextest := "cargo nextest run --no-fail-fast --status-level pass --failure-output immediate"

# List the available recipes
@default:
    just --list

# Rebuild committed `.sqlx/` offline metadata from a disposable SQLite database
db-prepare:
    #!/usr/bin/env bash
    set -euo pipefail
    tmp="$(mktemp -d "${TMPDIR:-/tmp}/viz-sqlx.XXXXXX")"
    backup="$tmp/sqlx-backup"
    cleanup() {
      status=$?
      if [ "$status" -ne 0 ] && [ -d "$backup" ]; then
        rm -rf .sqlx
        mv "$backup" .sqlx
      fi
      rm -rf "$tmp"
      exit "$status"
    }
    trap cleanup EXIT
    export DATABASE_URL="sqlite:$tmp/viz.sqlite3"
    unset SQLX_OFFLINE
    sqlx database create --database-url "$DATABASE_URL"
    sqlx migrate run --database-url "$DATABASE_URL" --source crates/viz-server/migrations
    if [ -d .sqlx ]; then
      mv .sqlx "$backup"
    fi
    cargo sqlx prepare --workspace -- --all-targets

# Verify committed `.sqlx/` offline metadata matches the current schema and queries
db-check:
    #!/usr/bin/env bash
    set -euo pipefail
    tmp="$(mktemp -d "${TMPDIR:-/tmp}/viz-sqlx.XXXXXX")"
    trap 'rm -rf "$tmp"' EXIT
    export DATABASE_URL="sqlite:$tmp/viz.sqlite3"
    unset SQLX_OFFLINE
    sqlx database create --database-url "$DATABASE_URL"
    sqlx migrate run --database-url "$DATABASE_URL" --source crates/viz-server/migrations
    cargo sqlx prepare --check --workspace -- --all-targets

[private]
build-mock-acp:
    cargo build --quiet --package viz-mock-acp --bin viz-mock-acp

[private]
run-test *flags:
    just build-mock-acp
    {{ nextest }} {{ if flags == "" { "--workspace" } else { flags } }}

[private]
run-clippy *flags:
    cargo clippy {{ if flags == "" { "--workspace" } else { flags } }} --all-targets --no-deps -- -D warnings
    {{ if flags == "" { "cargo clippy --locked -p viz --no-default-features --all-targets --no-deps -- -D warnings" } else { "true" } }}
    cargo clippy --workspace --lib --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations
    cargo clippy -p viz --bins --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations

[private]
run-arch *flags:
    {{ nextest }} -p viz --no-default-features --test arch {{ flags }}

# Format the tree with treefmt, e.g. `just fmt --fail-on-change`
fmt *flags:
    treefmt {{ flags }}

# Run Clippy (workspace, headless viz, and unused_crate_dependencies)
clippy *flags: (run-clippy flags)

# Run architectural invariant tests (`crates/viz/tests/arch.rs`)
arch *flags: (run-arch flags)

# Run tests with nextest, e.g. `just test -p viz-server`
test *flags: (run-test flags)

# Run headless E2E `e2e` tests, e.g. `just smoke prompt_history`
smoke *flags:
    just build-mock-acp
    {{ nextest }} -p viz --no-default-features --test e2e {{ flags }}

# Full verification gate (treefmt, clippy, unused deps, arch, tests)
verify *flags:
    treefmt --fail-on-change
    just run-clippy {{ flags }}
    just run-arch
    just run-test {{ flags }}

# Run LLVM source-based coverage via cargo-llvm-cov, e.g. `just cov --summary-only` or `just cov -p viz-protocol`
cov *flags:
    mkdir -p target/llvm-cov
    cargo build --quiet --package viz-mock-acp --bin viz-mock-acp --target-dir target/llvm-cov-target
    cargo llvm-cov nextest --ignore-filename-regex '/nix/store/' {{ if flags =~ '(^| )(-p|--package)( |$)' { flags } else { "--workspace " + flags } }}

# Generate an HTML coverage report under `target/llvm-cov/html/index.html`
cov-html *flags: (cov "--html" flags)
    @echo "HTML report: target/llvm-cov/html/index.html"

# Generate an LCOV coverage report at `target/llvm-cov/lcov.info`
cov-lcov *flags: (cov "--lcov" "--output-path" "target/llvm-cov/lcov.info" flags)
    @echo "LCOV report: target/llvm-cov/lcov.info"

# Run workspace-wide coverage driven solely by the black-box E2E suite
cov-smoke *flags:
    mkdir -p target/llvm-cov
    cargo build --quiet --package viz-mock-acp --bin viz-mock-acp --target-dir target/llvm-cov-target
    cargo llvm-cov nextest --workspace --ignore-filename-regex '/nix/store/' -E 'package(viz) & binary(e2e)' {{ flags }}

# Manage isolated dev sandboxes, e.g. `just dev up --name smoke`
dev *args:
    just build-mock-acp
    cargo build --quiet --package viz --bin viz
    cargo run --quiet --package viz-dev --bin viz-dev -- {{ args }}

# Build the Nix package (`nix build .#viz`)
build *flags:
    nix build .#viz {{ flags }}
