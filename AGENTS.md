# AGENTS.md

Single-user workspace for ACP harnesses, Git review, persistent bots, and tailnet federation. Each environment owns its SQLite state; harnesses own model execution.

Keep this file slim: anything mechanically checkable belongs in Rust types, SQLite constraints, `[workspace.lints]` ([Cargo.toml](Cargo.toml)), or [crates/viz/tests/arch.rs](crates/viz/tests/arch.rs) — not prose.

## Architecture: The Simplest Projection

**SQLite is the program; processes are disposable.** Aim for the simplest, cleanest, most extensible projection of the product into code so iterating on it naturally guides engineers and agents down the happy path—making whole classes of bugs, races, and accidental complexity impossible by construction. Never chase edge cases with extra state, loops, or synchronization—fix the underlying data structure, schema, protocol, or ownership boundary instead, and look up established patterns before inventing custom plumbing.

- **Delete copies instead of reconciling them.** Every fact has one owner; never maintain two live copies that need synchronization.
- **Store facts by lifetime.** Immutable declarative config lives in `$XDG_CONFIG_HOME` (`ConfigRoot`); durable state lives in SQLite or Git under `$XDG_STATE_HOME` (`StateRoot`); ephemeral runtime observations travel as latest-wins presence and are never stored.
- **Minimal owned state.** Defer to `.git` (worktrees, branches) and ACP harnesses (session options, commands) whenever they already own the truth.
- **Facts are rows; intent → effect → outcome.** Commit durable state before external effects; execute outside transactions; commit fenced idempotent outcomes. Crash, restart, reboot, and upgrade are one event.
- **One owner per live resource.** Live processes, sockets, and actors are owned by single tasks communicating via messages.
- **Derive; never invalidate.** Compute on demand; memoize only by immutable keys (revisions, digests).
- **Thin clients.** Shared client rules live in `viz-client`, shared presentation copy in `viz-transcript::present`, and policy in `viz-server`.

## Coding & Review Standards

Push invariants as high as possible: **Rust types → SQLite constraints → Clippy & `arch.rs`**.

- **Pit-of-success APIs (review criterion):** Every boundary, schema, and module should make safe extension the path of least resistance and misuse hard or unrepresentable. Flag footguns, implicit ordering/coupling, or brittle invariants in review.
- **Types first:** Model states as data-carrying enums and validated boundary newtypes, exhaustive `match`, RAII `Drop` guards, and zero `bool` flags standing in for enums.
- **Minimize free functions:** Prefer methods and associated functions on domain types whenever there is a clear receiver or owning type. Treat unnecessary free functions as a review finding.
- **Anti-golf (readable beats short):** Simplicity comes from deleting concepts, layers, and duplication — never from compressing names, packing tuples, chaining obscure combinators, or stripping invariant docs.
- **No compatibility shims:** Change wire types, RPCs, CLI flags, and migrations directly — no backwards-compatibility shims, legacy state detectors, or comments about prior designs. Commit verified slices linearly with Conventional Commits (recording rationale and alternatives in the body).

## Testing

Every test must earn its context cost:

1. **E2E black-box first** (`crates/viz/tests/e2e/`) as far as practical, driving the real `viz` binary/daemon and fixtures (`echo_acp.py`, `insta` desktop scene snapshots).
2. **Crate integration tests** (`crates/<lib>/tests/`) against public APIs for non-binary crates where E2E is impractical (parsers, folds, wire round-trips, `proptest` invariants, schema constraints).
3. **Never write unit tests** in `src/` (enforced by `arch.rs`), and **do not mock external services** (e.g. Discord).

## Repository Map & Guides (Progressive Disclosure)

Read deeper guides only when working in that area (`arch.rs` enforces the crate DAG):

| Crate | Owns |
|---|---|
| `viz-protocol` | Wire types, IDs, RPC contracts, `operations!` registry |
| `viz-config` | Config parsing, endpoints, `ConfigRoot`/`StateRoot`, base16 schemes |
| `viz-rpc` | Local Unix + tailnet TCP (`whois` admission) transport & framing |
| `viz-git` | Git checkout, diff, branch, worktree, watch via `git` CLI |
| `viz-platform` | Chat platform adapters (Discord via serenity) |
| `viz-acp` | ACP subprocess supervision, sessions, failure classification |
| `viz-transcript` | Transcript fold + canonical copy (`present`) |
| `viz-draft-markdown` | Shared Markdown draft highlighting & editing |
| `viz-server` | Durable SQLite state, business rules, live task owners, peer routing |
| `viz-client` | Connection loop, replica fold, and rules shared by >1 frontend |
| `viz-desktop` / `viz-tui` | Thin Rune desktop and Ratatui terminal frontends |
| `viz` | Single binary: CLI, daemon, desktop/TUI launch, `tests/arch.rs`, `tests/e2e/` |

- **Active plan & waves:** [PLAN.md](PLAN.md)
- **Server (migrations, change capture, sandboxes):** [crates/viz-server/AGENTS.md](crates/viz-server/AGENTS.md)
- **Desktop (Rune UI, `app-audit`, headless scenes):** [crates/viz-desktop/AGENTS.md](crates/viz-desktop/AGENTS.md)
- **Mechanical checks:** [crates/viz/tests/arch.rs](crates/viz/tests/arch.rs) · **Config example:** [config.example.toml](config.example.toml)

## Verification

Run inside the Nix dev shell (`direnv exec . ...`; see `just --list`):

```sh
just verify                # treefmt, clippy (workspace + headless + unused deps), arch, nextest
just verify -p <crate>     # focused verification for one or more crates
just cov                   # LLVM coverage via cargo-llvm-cov (`just cov-smoke`, `just cov-html`, `just cov-lcov`)
```

Run `just build` (`nix build .#viz`, after `git add`ing new files) before the final commit of a wave. Always use `scripts/sandbox` for manual daemon testing — never touch `~/.local/state/viz` or the live daemon.
