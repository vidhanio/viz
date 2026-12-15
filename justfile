server_db := justfile_directory() / "target/sqlx-server.sqlite3"
client_db := justfile_directory() / "target/sqlx-client.sqlite3"
export DATABASE_URL := "sqlite:" + server_db
export CLIENT_DATABASE_URL := "sqlite:" + client_db

nextest := "cargo nextest run --no-fail-fast --status-level pass --failure-output immediate"

# List the available recipes
@default:
    just --list

# Recreate the disposable SQLite databases used by sqlx compile-time checks
[private]
db:
    mkdir -p target
    rm -f "{{ server_db }}" "{{ server_db }}-shm" "{{ server_db }}-wal" "{{ client_db }}" "{{ client_db }}-shm" "{{ client_db }}-wal"
    sqlx database create --database-url "$DATABASE_URL"
    sqlx migrate run --database-url "$DATABASE_URL" --source crates/viz-server/migrations
    sqlx database create --database-url "$CLIENT_DATABASE_URL"
    sqlx migrate run --database-url "$CLIENT_DATABASE_URL" --source crates/viz-client/migrations

[private]
run-clippy *flags:
    cargo clippy {{ if flags == "" { "--workspace" } else { flags } }} --all-targets --no-deps -- -D warnings
    {{ if flags == "" { "cargo clippy --locked -p viz --no-default-features --all-targets --no-deps -- -D warnings" } else { "true" } }}
    cargo clippy --workspace --lib --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations
    cargo clippy -p viz --bins --no-deps -- -D unused_crate_dependencies -A unfulfilled_lint_expectations

[private]
run-arch *flags:
    {{ nextest }} -p viz --no-default-features --test arch {{ flags }}

[private]
run-test *flags:
    {{ nextest }} {{ if flags == "" { "--workspace" } else { flags } }}

# Format the tree with treefmt, e.g. `just fmt --fail-on-change`
fmt *flags:
    treefmt {{ flags }}

# Run Clippy (workspace, headless viz, and unused_crate_dependencies)
clippy *flags: db (run-clippy flags)

# Run architectural invariant tests (`crates/viz/tests/arch.rs`)
arch *flags: db (run-arch flags)

# Run tests with nextest, e.g. `just test -p viz-server`
test *flags: db (run-test flags)

# Run headless E2E `e2e` tests, e.g. `just smoke prompt_history`
smoke *flags: db
    {{ nextest }} -p viz --no-default-features --test e2e {{ flags }}

# Full verification gate (treefmt, clippy, unused deps, arch, tests)
verify *flags: db
    treefmt --fail-on-change
    just run-clippy {{ flags }}
    just run-arch
    just run-test {{ flags }}

# Run LLVM source-based coverage via cargo-llvm-cov, e.g. `just cov --summary-only` or `just cov -p viz-protocol`
cov *flags: db
    mkdir -p target/llvm-cov
    cargo llvm-cov nextest --ignore-filename-regex '/nix/store/' {{ if flags =~ '(^| )(-p|--package)( |$)' { flags } else { "--workspace " + flags } }}

# Generate an HTML coverage report under `target/llvm-cov/html/index.html`
cov-html *flags: (cov "--html" flags)
    @echo "HTML report: target/llvm-cov/html/index.html"

# Generate an LCOV coverage report at `target/llvm-cov/lcov.info`
cov-lcov *flags: (cov "--lcov" "--output-path" "target/llvm-cov/lcov.info" flags)
    @echo "LCOV report: target/llvm-cov/lcov.info"

# Run workspace-wide coverage driven solely by the black-box E2E suite
cov-smoke *flags: db
    mkdir -p target/llvm-cov
    cargo llvm-cov nextest --workspace --ignore-filename-regex '/nix/store/' -E 'package(viz) & binary(e2e)' {{ flags }}

# Build the Nix package (`nix build .#viz`)
build *flags:
    nix build .#viz {{ flags }}
