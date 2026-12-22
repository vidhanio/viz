set positional-arguments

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

# Resolve the absolute path to a freshly built `viz-mock-acp` binary
[private]
@mock-acp-bin:
    #!/usr/bin/env bash
    set -euo pipefail
    bin="$(cargo build --quiet --message-format=json-render-diagnostics --package viz-mock-acp --bin viz-mock-acp | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)"
    test -n "$bin"
    readlink -f "$bin"

[private]
run-clippy *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "$#" -eq 0 ]; then
        cargo clippy --workspace --all-targets --no-deps -- -D warnings
        cargo clippy --locked -p viz --no-default-features --all-targets --no-deps -- -D warnings
    else
        cargo clippy "$@" --all-targets --no-deps -- -D warnings
    fi
    cargo clippy --workspace --lib --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations
    cargo clippy -p viz --bins --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations

[private]
run-arch *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ nextest }} -p viz --no-default-features --test arch "$@"

[private]
run-test *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    bin="$(just mock-acp-bin)"
    test -n "$bin"
    if [ "$#" -eq 0 ]; then
        VIZ_MOCK_ACP_BIN="$bin" {{ nextest }} --workspace
    else
        VIZ_MOCK_ACP_BIN="$bin" {{ nextest }} "$@"
    fi

# Format the tree with treefmt, e.g. `just fmt --fail-on-change`
fmt *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    treefmt "$@"

# Run Clippy (workspace, headless viz, and unused_crate_dependencies)
clippy *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    just run-clippy "$@"

# Run architectural invariant tests (`crates/viz/tests/arch.rs`)
arch *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    just run-arch "$@"

# Run tests with nextest, e.g. `just test -p viz-server`
test *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    just run-test "$@"

# Run headless E2E `e2e` tests, e.g. `just smoke prompt_history`
smoke *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    bin="$(just mock-acp-bin)"
    test -n "$bin"
    VIZ_MOCK_ACP_BIN="$bin" {{ nextest }} -p viz --no-default-features --test e2e "$@"

# Full verification gate (treefmt, clippy, unused deps, arch, tests)
verify *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    treefmt --fail-on-change
    just run-clippy "$@"
    just db-check
    just run-arch
    if [ "$#" -eq 0 ]; then
        just run-test --workspace -E 'not (package(viz) & binary(arch))'
    else
        just run-test "$@" -E 'not (package(viz) & binary(arch))'
    fi

# Run LLVM source-based coverage via cargo-llvm-cov, e.g. `just cov --summary-only` or `just cov -p viz-protocol`
cov *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/llvm-cov
    bin="$(just mock-acp-bin)"
    test -n "$bin"
    if [[ "$*" == *" -p "* || "$*" == *" --package "* || "$*" == *"--package="* || "$*" == -p* || "$*" == --package* ]]; then
        VIZ_MOCK_ACP_BIN="$bin" cargo llvm-cov nextest --ignore-filename-regex '/nix/store/' "$@"
    else
        VIZ_MOCK_ACP_BIN="$bin" cargo llvm-cov nextest --ignore-filename-regex '/nix/store/' --workspace "$@"
    fi

# Generate an HTML coverage report under `target/llvm-cov/html/index.html`
cov-html *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    just cov --html "$@"
    echo "HTML report: target/llvm-cov/html/index.html"

# Generate an LCOV coverage report at `target/llvm-cov/lcov.info`
cov-lcov *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    just cov --lcov --output-path target/llvm-cov/lcov.info "$@"
    echo "LCOV report: target/llvm-cov/lcov.info"

# Run workspace-wide coverage driven solely by the black-box E2E suite
cov-smoke *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/llvm-cov
    bin="$(just mock-acp-bin)"
    test -n "$bin"
    VIZ_MOCK_ACP_BIN="$bin" cargo llvm-cov nextest --workspace --ignore-filename-regex '/nix/store/' -E 'package(viz) & binary(e2e)' "$@"

# Manage isolated dev sandboxes, e.g. `just dev up --name smoke`
dev *args:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --quiet --bins --package viz --package viz-mock-acp
    cargo run --quiet --package viz-dev --bin viz-dev -- "$@"

# Build the Nix package (`nix build .#viz`)
build *flags:
    #!/usr/bin/env bash
    set -euo pipefail
    nix build .#viz "$@"
