# AGENTS.md

Single-user personal workspace for ACP coding harnesses, Git worktrees, lean bots, and tailnet federation. Each computer owns its conversations in SQLite; harnesses own model execution.

Keep this file slim: anything mechanically checkable belongs in Rust types, SQLite constraints, `[workspace.lints]` ([Cargo.toml](Cargo.toml)), or [crates/viz/tests/arch.rs](crates/viz/tests/arch.rs) — not prose.

## Architecture: Radical Simplicity

Aim for the smallest, clearest projection of `viz` into code so an engineer or agent can hold the entire system in their head and naturally fall down the happy path.

- **A crash interrupts. The user retries.** On startup, mark `running` turns `interrupted`. Never guess whether an external effect happened, never freeze/replay deliveries, and never build 2PC sagas or outbox engines.
- **Live things live in memory, never in SQLite.** Pending ACP questions (`oneshot::Sender`), harness options/commands, setup failures, typing indicators, and Discord dedup live in memory — if the process dies, they die with it.
- **Store facts by lifetime.** Read-only declarative config lives in `$XDG_CONFIG_HOME` (`ConfigRoot`); mutable state lives in SQLite or Git under `$XDG_STATE_HOME` (`StateRoot`).
- **Defer to existing owners.** Git owns worktrees; ACP harnesses own sessions; SQLite owns conversations, turns, entries, attachments, timers, and subagent links.
- **Never write a second Rust type system in SQLite.** Use SQLite for relational FKs, basic status enums, and `one running turn per thread` — never JSON-shape `CHECK` trees or lifecycle triggers duplicating Rust types.
- **The owner is trusted.** A `0600` local socket or a `whois`-admitted same-user tailnet peer has full access. Keep the `viz` CLI (the only agent orchestration interface; no MCP) free of HMAC segment tokens and multi-tier auth theater.
- **Litmus test:** Before adding any table, background task, cache, or state machine, ask: *"What happens to one human on a laptop if we don't build this?"* If the answer is *"once a year they press Retry or reopen the app,"* don't build it.

## Coding & Review Standards

Push invariants as high as possible: **Rust types → minimal SQLite constraints → Clippy & `arch.rs`**.

- **Pit-of-success APIs (review criterion):** Make safe extension the path of least resistance and misuse hard or unrepresentable. Flag over-engineering, speculative recovery machinery, and unnecessary layers as review findings.
- **Types first:** Model states as data-carrying enums and validated boundary newtypes, exhaustive `match`, RAII `Drop` guards, and zero `bool` flags standing in for enums.
- **Minimize free functions:** Prefer methods and associated functions on domain types whenever there is a clear receiver or owning type.
- **Anti-golf (readable beats short):** Simplicity comes from deleting concepts, layers, and duplication — never from compressing names, packing tuples, or stripping clarity.
- **No compatibility shims:** Change wire types, RPCs, CLI flags, and migrations directly — no backwards-compatibility shims or legacy detectors. Commit verified slices linearly with Conventional Commits.

## Testing

Every test must earn its context cost:

1. **Synchronous colocated unit tests** (`#[cfg(test)]` or sibling `tests.rs`) for pure internal logic (state transitions, parsers, validation, Markdown table wrap, Discord formatting) — **no `#[tokio::test]`, no I/O, and no mocks**.
2. **Crate integration & property tests** (`crates/<lib>/tests/`, `proptest`) against public APIs for codecs, invariants, and projections.
3. **E2E black-box & UI tests** (`crates/viz/tests/e2e/`, TUI `TestBackend` + `insta` scenes + focused PTY smoke tests, Rune `headless_runtime` + `--snap`) driving the real `viz` binary/daemon and `echo_acp.py`. **Do not mock external services** (e.g. Discord).

## Guides & References

- **Active plan & waves:** [PLAN.md](PLAN.md)
- **Server (migrations, sandboxes, E2E):** [crates/viz-server/AGENTS.md](crates/viz-server/AGENTS.md)
- **Desktop (Rune UI, `app-audit`, headless scenes):** [crates/viz-desktop/AGENTS.md](crates/viz-desktop/AGENTS.md)
- **Mechanical checks:** [crates/viz/tests/arch.rs](crates/viz/tests/arch.rs) · **Config example:** [config.example.toml](config.example.toml)

## Verification

Run inside the Nix dev shell (`direnv exec . ...`; see `just --list`):

```sh
just verify                # treefmt, clippy (workspace + headless + unused deps), arch, nextest
just verify -p <crate>     # focused verification for one or more crates
just cov                   # LLVM coverage via cargo-llvm-cov
```

Run `just build` (`nix build .#viz`, after `git add`ing new files) before the final commit of a wave. Always use `just dev` (or `scripts/sandbox` before W1 completes) for manual daemon testing — never touch `~/.local/state/viz` or the live daemon.
