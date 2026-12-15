set shell := ["bash", "-euo", "pipefail", "-c"]

db_path := justfile_directory() / "target/sqlx-check.sqlite3"
export DATABASE_URL := "sqlite:" + db_path

nextest := "cargo nextest run --no-fail-fast --status-level pass --failure-output immediate"

# List the available recipes
@default:
    just --list

# Recreate the disposable SQLite database used by sqlx compile-time checks
[private]
db:
    mkdir -p target
    rm -f "{{ db_path }}" "{{ db_path }}-shm" "{{ db_path }}-wal"
    sqlx database create
    sqlx migrate run --source crates/viz-server/migrations
    sqlite3 "{{ db_path }}" < crates/viz-client/migrations/0001_launches.sql

[private]
run-clippy *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "{{ flags }}" ]; then
        cargo clippy {{ flags }} --all-targets --no-deps -- -D warnings
    else
        cargo clippy --workspace --all-targets --no-deps -- -D warnings
        cargo clippy --locked -p viz --no-default-features --all-targets --no-deps -- -D warnings
    fi
    cargo clippy --workspace --lib --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations
    cargo clippy -p viz --bins --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations

[private]
run-arch *flags:
    {{ nextest }} -p viz --no-default-features --test arch {{ flags }}

[private]
run-test *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "{{ flags }}" ]; then
        {{ nextest }} {{ flags }}
    else
        {{ nextest }} --workspace
    fi

# Format the tree with treefmt, e.g. `just fmt --fail-on-change`
fmt *flags:
    treefmt {{ flags }}

# Run Clippy (workspace, headless viz, and unused_crate_dependencies)
clippy *flags: db (run-clippy flags)

# Run architectural invariant tests (`crates/viz/tests/arch.rs`)
arch *flags: db (run-arch flags)

# Run tests with nextest, e.g. `just test -p viz-server`
test *flags: db (run-test flags)

# Run headless E2E `acp_smoke` tests, e.g. `just smoke prompt_history`
smoke *flags: db
    {{ nextest }} -p viz --no-default-features --test acp_smoke {{ flags }}

# Full verification gate (treefmt, clippy, unused deps, arch, tests)
verify *flags: db
    treefmt --fail-on-change
    just run-clippy {{ flags }}
    just run-arch
    just run-test {{ flags }}

# Run LLVM source-based coverage via cargo-llvm-cov, e.g. `just cov --summary-only` or `just cov -p viz-protocol`
cov *flags: db
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/llvm-cov
    case " {{ flags }} " in
        *" -p "*|*" --package "*) cargo llvm-cov nextest {{ flags }} ;;
        *) cargo llvm-cov nextest --workspace {{ flags }} ;;
    esac

# Generate an HTML coverage report under `target/llvm-cov/html/index.html`
cov-html *flags: (cov "--html" flags)
    @echo "HTML report: target/llvm-cov/html/index.html"

# Generate an LCOV coverage report at `target/llvm-cov/lcov.info`
cov-lcov *flags: (cov "--lcov" "--output-path" "target/llvm-cov/lcov.info" flags)
    @echo "LCOV report: target/llvm-cov/lcov.info"

# Run coverage on headless E2E `acp_smoke` tests
cov-smoke *flags: db
    mkdir -p target/llvm-cov
    cargo llvm-cov nextest -p viz --no-default-features --test acp_smoke {{ flags }}

# Build the Nix package (`nix build .#viz`)
build *flags:
    nix build .#viz {{ flags }}
