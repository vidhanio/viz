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
    blood test {{ if args == "" { "viz acp discord systemd" } else { args } }}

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
    ! grep -rnE --include='*.blood' --exclude='*_tests.blood' 'viz\.(daemon|store|workspace)\.' src/screen src/command src/gui

# Verify unit tests sit beside their modules and do not pull in the daemon
[private]
check-beside:
    @for f in $(find src pkg/acp pkg/discord pkg/systemd -name '*_tests.blood' -not -path '*/stories/*'); do \
      grep -q '^test "' "$f" || continue; \
      test -e "${f%_tests.blood}.blood" || { echo "$f: missing ${f%_tests.blood}.blood" >&2; exit 1; }; \
      ! grep -HnE 'viz\.daemon\.|InMemory\(' "$f" || exit 1; \
      case "$f" in src/screen/*|src/command/*|src/gui/*) ;; *) ! grep -HnE 'viz\.(screen|command|gui)\.' "$f" || exit 1 ;; esac; \
    done

# Check repository layout invariants
structure: check-names check-dag check-beside

# Build viz and the fake harness into OUT
build out=built:
    mkdir -p .blood {{ out }}
    flock .blood/build.lock blood build viz.main -o {{ out }}/viz
    flock .blood/build.lock blood build fake_agent.main -o {{ out }}/harness

# Run end-to-end SSH story test against built binaries
test-ssh out=built: (build out)
    command -v sshd >/dev/null || { echo "skip: no sshd"; exit 0; }
    VIZ_BUILT={{ out }} blood test --timeout 90 src/daemon/stories/ssh_tests.blood

# Run end-to-end terminal story test against built binaries
test-tui out=built: (build out)
    command -v tmux >/dev/null || { echo "skip: no tmux"; exit 0; }
    VIZ_BUILT={{ out }} blood test --timeout 90 src/daemon/stories/terminal_tests.blood

# Run the pre-commit gate
gate: structure check build lint test test-ssh test-tui fmt-check

# Run tests under AddressSanitizer + UBSan
asan:
    sup=$(mktemp); trap 'rm -f "$sup"' EXIT; echo 'leak:std.rt.pool_init_slot' >"$sup"; \
    ASAN_SYMBOLIZER_PATH=$(command -v llvm-symbolizer) LSAN_OPTIONS="suppressions=$sup" blood test --asan

# Run tests under ThreadSanitizer
tsan:
    blood test --tsan

# Run property tests across 50 seeds
seeds:
    blood test --seeds 50

# Run the deep gate (sanitizers + 50 seeds)
gate-deep: gate asan tsan seeds

# Open a private TUI demo, or capture a frame (`just tui --capture 140 34 C-p`)
tui *args: build
    @unset VIZ_THREAD VIZ_CONFIG; \
    dir=$(mktemp -d /tmp/viz-tui.XXXXXX); \
    export VIZ_DIR="$dir"; \
    trap 'tmux -S "$dir/mux" -f /dev/null kill-server 2>/dev/null || true; kill "${pid:-}" 2>/dev/null || true; wait "${pid:-}" 2>/dev/null || true; [ -n "${KEEP:-}" ] && echo "kept $dir" >&2 || rm -rf "$dir"' EXIT; \
    cp {{ built }}/viz {{ built }}/harness "$dir/"; \
    [ -n "${THEME:-}" ] && cp "$(realpath "$THEME")" "$dir/theme.toml" || true; \
    printf '[harnesses.script]\nname = "Demo Agent"\ncommand = ["%s/harness"]\n' "$dir" >"$dir/config.toml"; \
    cd "$dir"; \
    ./viz serve >log 2>&1 & pid=$!; \
    for _ in {1..100}; do ./viz threads >/dev/null 2>&1 && break; kill -0 "$pid" || { cat log >&2; exit 1; }; sleep .05; done; \
    root=$(./viz new "Reconnect stream"); \
    VIZ_THREAD=$root ./viz new "Check coverage" >/dev/null; \
    git init -q site && printf 'port = 8000\nhost = "localhost"\nretries = 3\n' >site/server.toml; \
    other=$(cd site && ../viz new "Review changes"); \
    ./viz send "$other" "run sed -i 's/8000/8080/; /retries/d' server.toml && echo tests >notes.md"; \
    timeout 8 ./viz wait "$other" >/dev/null; \
    ./viz send "$root" $'Check the client after a dropped connection.\npreview'; \
    timeout 8 ./viz wait "$root" >/dev/null; \
    set -- {{ args }}; \
    if [ $# -eq 0 ]; then ./viz tui; exit $?; fi; \
    [ "$1" = --capture ] || { echo "usage: just tui [--capture [WIDTH HEIGHT [KEY...]]]" >&2; exit 2; }; \
    shift; unset NO_COLOR HERDR_ENV; \
    tmux -S "$dir/mux" -f /dev/null new-session -d -x "${1:-140}" -y "${2:-34}" -s app bash -c 'export COLORTERM=truecolor; exec ./viz'; \
    for _ in {1..100}; do tmux -S "$dir/mux" -f /dev/null capture-pane -pt app | grep -Fq "Reconnect stream" && break; sleep .05; done; \
    if [ $# -gt 2 ]; then shift 2; tmux -S "$dir/mux" -f /dev/null send-keys -t app -- "$@"; sleep .2; fi; \
    tmux -S "$dir/mux" -f /dev/null capture-pane -pt app ${ANSI:+-e}

# Open a private desktop GUI demo, or render a PNG (`just gui --headless-daemon --headless-render out.png`)
gui *args: build
    @unset VIZ_THREAD VIZ_CONFIG; \
    orig="$PWD"; \
    dir=$(mktemp -d /tmp/viz-gui.XXXXXX); \
    export VIZ_DIR="$dir"; \
    trap 'kill "${pid:-}" 2>/dev/null || true; wait "${pid:-}" 2>/dev/null || true; [ -n "${KEEP:-}" ] && echo "kept $dir" >&2 || rm -rf "$dir"' EXIT; \
    cp {{ built }}/viz {{ built }}/harness "$dir/"; \
    [ -n "${THEME:-}" ] && cp "$(realpath "$THEME")" "$dir/theme.toml" || true; \
    printf '[harnesses.script]\nname = "Demo Agent"\ncommand = ["%s/harness"]\n' "$dir" >"$dir/config.toml"; \
    gui_args=(); prev=""; \
    for a in {{ args }}; do \
      if [ "$prev" = "--headless-render" ] && [[ "$a" != /* ]]; then gui_args+=("$orig/$a"); else gui_args+=("$a"); fi; \
      prev="$a"; \
    done; \
    cd "$dir"; \
    ./viz serve >log 2>&1 & pid=$!; \
    for _ in {1..100}; do ./viz threads >/dev/null 2>&1 && break; kill -0 "$pid" || { cat log >&2; exit 1; }; sleep .05; done; \
    root=$(./viz new "Reconnect stream"); \
    VIZ_THREAD=$root ./viz new "Check coverage" >/dev/null; \
    git init -q site && printf 'port = 8000\nhost = "localhost"\nretries = 3\n' >site/server.toml && git -C site add . && git -C site -c user.name=viz -c user.email=viz@local commit -qm init; \
    other=$(cd site && ../viz new "Review changes"); \
    ./viz send "$other" "run sed -i 's/8000/8080/; /retries/d' server.toml && echo tests >notes.md"; \
    timeout 8 ./viz wait "$other" >/dev/null; \
    ./viz send "$root" $'Check the client after a dropped connection.\npreview'; \
    timeout 8 ./viz wait "$root" >/dev/null; \
    ./viz gui "${gui_args[@]}"
