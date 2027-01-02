set shell := ["bash", "-euo", "pipefail", "-c"]

@default:
    just --list

# Type-check declared dependencies, capabilities, pure-core invariants and imports
check:
    blood check --frozen --all-errors pkg src tools/lab

# Enforce zero lint findings (including advice under blood-lint.json lexicon)
lint:
    #!/usr/bin/env bash
    set -euo pipefail
    out=$(blood lint --json pkg src tools/lab)
    if [[ "$out" != *'"count":0'* ]]; then
      blood lint pkg src tools/lab
      exit 1
    fi
    tmpd=$(mktemp -d)
    trap 'rm -rf "$tmpd"' EXIT
    printf 'Package {\n    name: "viz_guard"\n    caps: [.Fs, .Stdio]\n}\n' > "$tmpd/package.blood"
    cp tools/guard.blood "$tmpd/guard.blood"
    gout=$(cd "$tmpd" && blood --db "$tmpd/.db" lint --json guard.blood)
    if [[ "$gout" != *'"count":0'* ]]; then
      (cd "$tmpd" && blood --db "$tmpd/.db" lint guard.blood)
      exit 1
    fi
    echo "ok: 0 lint findings (lexicon enabled)"

# Detect unreachable dead code in the application (excluding standalone pkg/ SDKs)
dead:
    blood lint --dead --entry viz.main src

# Run structural repo invariants (pure SDKs, sealed newtypes, wiring, LOC)
guard:
    blood run tools/guard.blood

# Run Blood tests: all (default), pure, host, dst, changed, or a path
test target="all":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{target}}" in
      all)     exec blood test --skip-tag process pkg src tools/lab ;;
      pure)    exec blood test --skip-tag host --skip-tag process pkg src tools/lab ;;
      host)    exec blood test --tag host pkg src tools/lab ;;
      dst)     exec blood test tools/lab/dst_tests.blood ;;
      changed)
        mapfile -t files < <(git diff --name-only --diff-filter=d HEAD; git ls-files --others --exclude-standard)
        blood_files=()
        manifest_changed=0
        for f in "${files[@]}"; do
          [ -f "$f" ] || continue
          [[ "$f" == *.blood ]] || continue
          case "$(basename "$f")" in
            package.blood|workspace.blood) manifest_changed=1; continue ;;
          esac
          blood_files+=("$f")
        done
        if [ "$manifest_changed" -eq 1 ] || [ "${#blood_files[@]}" -eq 0 ]; then
          exec blood test --skip-tag host --skip-tag process pkg src tools/lab
        fi
        exec blood test --skip-tag process --all-reaching "${blood_files[@]}"
        ;;
      *)       exec blood test --all-reaching "{{target}}" ;;
    esac

# Build both executables locally
build:
    mkdir -p target/bin
    blood build viz.main -o target/bin/viz
    blood build lab.agent.main -o target/bin/scripted-agent

# Exercise real-process CLI & SIGKILL E2E tests against freshly built binaries
test-cli: build
    blood test --tag process tools/lab

# Run all non-process tests with overflow/underflow guards, memory scrubbing & no cache
test-scrub:
    BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 BLOOD_NO_VERDICT_CACHE=1 blood test --guard --skip-tag process pkg src tools/lab

fmt:
    treefmt --walk filesystem flake.nix nix

fmt-check:
    treefmt --walk filesystem --ci flake.nix nix

# Full release verification gate
gate: check lint dead guard (test "all") test-cli fmt-check
