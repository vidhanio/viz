set shell := ["bash", "-euo", "pipefail", "-c"]

@default:
    just --list

# Check declared dependencies, capabilities, pure-core invariants and imports
check:
    blood test tools/lab/boundaries_tests.blood
    blood check app pkg src tools/lab

lint:
    blood lint app pkg src tools/lab

# Run Blood tests: pure (default), host, all, changed, or a path
test target="pure":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{target}}" in
      pure)    exec blood test --skip-tag host --skip-tag process app pkg src tools/lab ;;
      host)    exec blood test --tag host app pkg src tools/lab ;;
      all)     exec blood test --skip-tag process app pkg src tools/lab ;;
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
        if [ "$manifest_changed" -eq 1 ]; then
          blood_files+=(tools/lab/boundaries_tests.blood)
        fi
        if [ "${#blood_files[@]}" -eq 0 ]; then
          exec blood test --skip-tag host --skip-tag process app pkg src tools/lab
        fi
        exec blood test --all-reaching "${blood_files[@]}"
        ;;
      *)       exec blood test --all-reaching "{{target}}" ;;
    esac

# Rebuild Lab from this checkout and replay a saved trace
replay file:
    mkdir -p target/bin
    blood build lab.main -o target/bin/lab
    target/bin/lab {{quote(file)}}

# Build both executables locally
build:
    mkdir -p target/bin
    blood build viz.main -o target/bin/viz
    blood build lab.agent.main -o target/bin/scripted-agent
    blood build lab.main -o target/bin/lab

# Exercise only the freshly built CLI
test-cli: build
    blood test --tag process tools/lab

fmt:
    treefmt --walk filesystem flake.nix nix

fmt-check:
    treefmt --walk filesystem --ci flake.nix nix

gate: check lint (test "all") test-cli fmt-check
