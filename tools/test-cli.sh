set -euo pipefail

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export HOME="$scratch" XDG_STATE_HOME="$scratch/state" XDG_CONFIG_HOME="$scratch/config"
export VIZ_STATE="$scratch/state/viz" VIZ_CONFIG="$scratch/config/viz/config.toml"
out="$scratch/out"
err="$scratch/err"

target/bin/viz --help >"$out" 2>"$err"
grep -Fq 'Usage: viz --help' "$out"
test ! -s "$err"

unavailable() {
    local status=0
    target/bin/viz "$@" >"$out" 2>"$err" || status=$?
    test "$status" -eq 2
    test ! -s "$out"
    diff -u <(printf '%s is unavailable in this build\n' "viz${*:+ $*}") "$err"
}

unavailable
unavailable tui
unavailable desktop
unavailable server run
unavailable unknown
unavailable --unknown
test ! -e "$XDG_STATE_HOME"
test ! -e "$XDG_CONFIG_HOME"
