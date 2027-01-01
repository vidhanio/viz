set shell := ["bash", "-euo", "pipefail", "-c"]

@default:
    just --list

# Check declared dependencies, capabilities, pure-core invariants and imports
check:
    blood check --frozen pkg src tools/lab

lint:
    #!/usr/bin/env bash
    set -euo pipefail
    blood lint pkg src tools/lab
    tmpd=$(mktemp -d)
    trap 'rm -rf "$tmpd"' EXIT
    printf 'Package {\n    name: "viz_guard"\n    caps: [.Fs, .Stdio]\n}\n' > "$tmpd/package.blood"
    cp tools/guard.blood "$tmpd/guard.blood"
    (cd "$tmpd" && blood --db "$tmpd/.db" lint guard.blood)

guard:
    blood run tools/guard.blood

# Run Blood tests: pure (default), host, all, changed, or a path
test target="pure":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{target}}" in
      pure)    exec blood test --skip-tag host --skip-tag process pkg src tools/lab ;;
      host)    exec blood test --tag host pkg src tools/lab ;;
      all)     exec blood test --skip-tag process pkg src tools/lab ;;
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

# Exercise only the freshly built CLI
test-cli: build
    blood test --tag process tools/lab

# Run all non-process tests under runtime memory scrubbing & cache bypass
test-scrub:
    BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 BLOOD_NO_VERDICT_CACHE=1 blood test --skip-tag process pkg src tools/lab

fmt:
    treefmt --walk filesystem flake.nix nix

fmt-check:
    treefmt --walk filesystem --ci flake.nix nix

gate: check lint guard (test "all") test-cli fmt-check
