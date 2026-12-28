set shell := ["bash", "-euo", "pipefail", "-c"]

built := justfile_directory() / "target/bin"

# List available recipes
@default:
    just --list

# Type-check our workspace packages
check *args:
    blood check {{ if args == "" { "viz acp discord systemd fake_agent" } else { args } }}

# Run tests (pass e.g. `-k PATTERN`)
test *args:
    blood test --release {{ if args == "" { "--all-reaching viz acp discord systemd" } else { args } }}

# Run tests in dev mode (-O0) for deep checks
test-dev *args:
    blood test {{ if args == "" { "--all-reaching viz acp discord systemd" } else { args } }}

# Format Nix files
fmt *args:
    treefmt {{ args }}

# Check Nix formatting without modifying files
fmt-check:
    treefmt --ci

# Lint Blood sources and forbid test-only public exports
lint:
    out=$(blood lint src pkg/acp pkg/discord pkg/systemd tools 2>&1) || { printf '%s\n' "$out"; exit 1; }; \
    printf '%s\n' "$out"; \
    test "$(grep -cF 'lint[unwired_export]' <<<"$out" || true)" -eq 0

# Verify no stray manifest filenames exist under src/
[private]
check-names:
    ! find src -name workspace.blood -o -name package.blood | grep -q .

# Verify the source dependency graph is acyclic and respects client boundaries
[private]
check-dag:
    graph=$(blood map src --deps) && ! grep -q '^cycle:' <<<"$graph"
    ! grep -rnE 'viz\.(daemon|store|workspace|desktop|screen|command|stage)\.' src/scene
    ! grep -rnE --include='*.blood' --exclude='*_tests.blood' 'viz\.(daemon|store|workspace|stage)\.' src/screen src/command src/desktop
    ! grep -rnE 'viz\.stage\.' src/main.blood
    ! grep -rnE 'viz\.scene\.' src/main.blood

# Verify unit tests sit beside their modules and do not pull in the daemon
[private]
check-beside:
    @for f in $(find src pkg/acp pkg/discord pkg/systemd -name '*_tests.blood' -not -path '*/stories/*'); do \
      grep -q '^test "' "$f" || continue; \
      test -e "${f%_tests.blood}.blood" || { echo "$f: missing ${f%_tests.blood}.blood" >&2; exit 1; }; \
      ! grep -HnE 'viz\.daemon\.|InMemory\(' "$f" || exit 1; \
      case "$f" in src/screen/*|src/command/*|src/desktop/*) ;; *) ! grep -HnE 'viz\.(screen|command|desktop)\.' "$f" || exit 1 ;; esac; \
    done

# Check repository layout invariants
structure: check-names check-dag check-beside

# Build viz, the fake harness and stage into OUT
build out=built:
    mkdir -p .blood {{ out }}
    flock .blood/build.lock blood build viz.main -o {{ out }}/viz
    flock .blood/build.lock blood build fake_agent.main -o {{ out }}/harness
    flock .blood/build.lock blood build viz.stage.main -o {{ out }}/stage

[private]
test-ssh-only out=built:
    command -v sshd >/dev/null || { echo "skip: no sshd"; exit 0; }
    VIZ_BUILT={{ out }} blood test --release --timeout 90 src/daemon/stories/ssh_tests.blood

[private]
test-tui-only out=built:
    command -v tmux >/dev/null || { echo "skip: no tmux"; exit 0; }
    VIZ_BUILT={{ out }} blood test --release --timeout 90 src/daemon/stories/terminal_tests.blood

# Run end-to-end SSH story test against built binaries
test-ssh out=built: (build out) (test-ssh-only out)

# Run end-to-end terminal story test against built binaries
test-tui out=built: (build out) (test-tui-only out)

# Run the pre-commit gate
gate: structure check build lint test test-ssh-only test-tui-only fmt-check

# Run tests under AddressSanitizer + UBSan
asan *args:
    sup=$(mktemp); trap 'rm -f "$sup"' EXIT; echo 'leak:std.rt.pool_init_slot' >"$sup"; \
    ASAN_SYMBOLIZER_PATH=$(command -v llvm-symbolizer) LSAN_OPTIONS="suppressions=$sup" blood test --asan {{ if args == "" { "--all-reaching viz acp discord systemd" } else { args } }}

# Run tests under ThreadSanitizer
tsan *args:
    blood test --tsan {{ if args == "" { "--all-reaching viz acp discord systemd" } else { args } }}

# Run property tests across 50 seeds
seeds *args:
    {{ if args == "" { "blood test --seeds 50 viz && blood test --seeds 50 acp discord systemd" } else { "blood test --seeds 50 " + args } }}

# Run the deep gate (dev tests + sanitizers + 50 seeds)
gate-deep: gate test-dev asan tsan seeds

# Play scenes in both clients (pass e.g. `test scenes`, `capture scenes OUT`, `preview scenes/working.json --surface tui`)
stage *args: build
    @unset VIZ_STATE VIZ_DIR VIZ_THREAD VIZ_CONFIG && {{built}}/stage {{args}}

# Play a scene in the terminal client (pass e.g. `preview scenes/working.json --surface tui`)
tui *args='test scenes/conversation.json --surface tui': build
    @unset VIZ_STATE VIZ_DIR VIZ_THREAD VIZ_CONFIG && {{built}}/stage {{args}}

# Play a scene in the desktop client (pass e.g. `capture scenes/working.json OUT --surface desktop`)
desktop *args='preview scenes/conversation.json --surface desktop': build
    @unset VIZ_STATE VIZ_DIR VIZ_THREAD VIZ_CONFIG && {{built}}/stage {{args}}

# Watch a scene play out step by step in a desktop window (or pass `--out DIR` for numbered PNGs + manifest)
tour *args='scenes/working.json --surface desktop': build
    @unset VIZ_STATE VIZ_DIR VIZ_THREAD VIZ_CONFIG && {{built}}/stage watch {{args}}
