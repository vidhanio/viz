set -euo pipefail

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export HOME="$scratch" XDG_STATE_HOME="$scratch/state" XDG_CONFIG_HOME="$scratch/config"
export VIZ_STATE="$scratch/state/viz" VIZ_CONFIG="$scratch/config/viz/config.toml"
out="$scratch/out"
err="$scratch/err"

target/bin/viz --help >"$out" 2>"$err"
grep -Fq 'Usage: viz' "$out"
grep -Fq 'Examples:' "$out"
grep -Fq 'Exit codes:' "$out"
for cmd in run send stop show search list models usage project thread completions; do
    grep -Fq "$cmd" "$out"
done
test ! -s "$err"

for shell in bash zsh fish; do
    target/bin/viz completions "$shell" >"$out" 2>"$err"
    grep -Fq 'viz' "$out"
    test ! -s "$err"
done

unavailable() {
    local status=0
    target/bin/viz "$@" >"$out" 2>"$err" || status=$?
    test "$status" -eq 2
    test ! -s "$out"
    test -s "$err"
}

exact_unavailable() {
    local status=0
    target/bin/viz "$@" >"$out" 2>"$err" || status=$?
    test "$status" -eq 2
    test ! -s "$out"
    diff -u <(printf '%s is unavailable in this build\n' "viz${*:+ $*}") "$err"
}

unavailable
exact_unavailable tui
exact_unavailable desktop
unavailable unknown
unavailable --unknown
unavailable history 1
unavailable page 1 latest 3
unavailable create 1
unavailable harnesses
unavailable thread list
unavailable run hello --id 1
unavailable run --stdin
unavailable send 1 --stdin
test ! -e "$XDG_STATE_HOME"
test ! -e "$XDG_CONFIG_HOME"
