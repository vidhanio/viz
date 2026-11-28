# AGENTS.md

viz is a single-user workspace for running ACP harnesses on code across environments: run agents, review their work across Git checkouts, follow delegation, and find things. Each environment stores its state in SQLite and can delegate tasks to peers over SSH. Harnesses run every model over ACP; viz owns no model loop.

Development is active and single-user. Change configs, wire types, and clients directly, without compatibility shims. Improve an existing surface rather than adding one. Delete what becomes redundant in the same change. Pick a good default rather than adding a setting.

## Gate

Enter the dev shell (`direnv allow` or `nix develop`), then:

```sh
treefmt --fail-on-change
cargo clippy --workspace --all-targets -- -D warnings
```

Crates with their own run and verify steps have their own `AGENTS.md` (see below).

## Rules

- **No tests.** No unit or integration tests, `cargo test`, fixtures, or faux-model harnesses. Verify invariants from code, and exercise real binaries against a temporary state directory without touching a running server's state.
- **Caching is cope.** Fix the data structure, query, I/O path, or render work instead of adding caches, TTL maps, or memoization. Cache only across real network, process, or GPU-decode boundaries, with explicit bounds and invalidation.
- **Use conventional libraries for hard problems.** Parsing, process supervision, file watching, atomic I/O, and similar work go through well-known crates, not hand-rolled code. Delete the hand-rolled version when adopting one.
- **Doc comments only.** Use `///` and `//!`, never `//`. Rationale lives in doc comments and `*.example.toml`. There is no `docs/`, no ADRs, and no session logs.
- **Document incidents, not directives.** When code guards against a non-obvious failure, say what fails (trigger, consequence) and why this shape prevents it, so a later reader can judge whether the guard still matters. Don't write "always" or "never" orders. A guard whose reason can't be stated is a candidate for deletion.
- **Workspace dependencies.** Declare them under `[workspace.dependencies]` in the root `Cargo.toml` and inherit with `.workspace = true`.
- **Commits.**
  - Commit each coherent change once it passes the gate. Keep API and config changes together with their callers and generated artifacts.
  - Use lowercase Conventional Commit subjects and signed commits.
  - Keep history linear: rebase and fast-forward.
  - Never commit local config or print secrets.
- **Commit bodies are case briefs.** The log is the decision record. Write non-trivial bodies so `git log` traces a decision's lineage:
  - **Facts:** what was observed (bug, incident, measurement, or request), with concrete triggers.
  - **Issue:** the question the change answers.
  - **Holding:** what was decided and changed.
  - **Reasoning:** why, naming each rejected alternative.
  - **Precedent:** the prior commits this builds on, refines, or overturns, by short hash.

  Trivial commits (formatting, typos, regenerated artifacts) need only a subject.

## Where to look

- Crate boundaries and architecture: root `Cargo.toml`, and each crate's `//!` docs in `src/lib.rs` or `src/main.rs`.
- Server work (storage, migrations, wire schema, local runs): `crates/viz-server/AGENTS.md`.
- Desktop work (UI rules, scenes, Rune): `crates/viz-desktop/AGENTS.md`.
- Configuration keys and `Secret` syntax: `config.example.toml` and `crates/viz-config`. Config is one TOML file with a table per program (`[server]`, `[client]`, `[desktop]`). Project settings live in-app.
- Packaging and Home Manager: `flake.nix` and `nix/home-module.nix` (`nix build .#server .#desktop`).
