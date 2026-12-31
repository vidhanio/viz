set shell := ["bash", "-euo", "pipefail", "-c"]

@default:
    just --list

# Check declared dependencies, capabilities and imports including tests
structure:
    python3 tools/check-boundaries.py
    blood check app src tools/lab

check: structure

lint:
    blood lint app src tools/lab

# Run the project's Blood tests
test:
    blood test app src tools/lab

# Build both executables locally
build:
    mkdir -p target/bin
    blood build viz.main -o target/bin/viz
    blood build lab.main -o target/bin/lab

# Exercise only the freshly built CLI
test-cli: build
    bash tools/test-cli.sh

fmt:
    treefmt --walk filesystem flake.nix nix

fmt-check:
    treefmt --walk filesystem --ci flake.nix nix

gate: check lint test test-cli fmt-check
