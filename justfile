set shell := ["bash", "-euo", "pipefail", "-c"]

@default:
    just --list

# Check declared dependencies, capabilities and imports including tests
structure:
    python3 tools/check-boundaries.py
    blood check app pkg src tools/lab

check: structure

lint:
    blood lint app pkg src tools/lab

# Run all Blood tests, a path, or the consumers of changed files
test target="all":
    python3 tools/test.py {{quote(target)}}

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
    bash tools/test-cli.sh
    python3 tools/process-tests.py

fmt:
    treefmt --walk filesystem flake.nix nix

fmt-check:
    treefmt --walk filesystem --ci flake.nix nix

gate: check lint test test-cli fmt-check
