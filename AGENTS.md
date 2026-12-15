# AGENTS.md

`viz` is a single-user workspace for running ACP harnesses, reviewing work across Git checkouts, and delegating across environments. Each environment owns its SQLite state and connects to peers over the owner’s tailnet. Harnesses own model execution.

This file is the single architectural source of truth (no separate `docs/` directory). Keep it short and map-like; whenever a rule can be enforced mechanically, put it in Rust types, SQLite constraints, Clippy, or `crates/viz/tests/arch.rs` rather than prose.

## Repository Map

| Crate | Owns | Must NOT depend on |
|---|---|---|
| `viz-protocol` | Shared wire types, IDs, RPC contracts, and the `operations!` registry that server dispatch, CLI commands, and `viz schema` are generated from | Any other `viz-*` crate |
| `viz-transcript` | Transcript fold + canonical presentation copy (`present`) | Anything beyond `viz-protocol` |
| `viz-config` | Configuration parsing, endpoint resolution, and shared base16 schemes and color roles | Client/server/UI crates |
| `viz-rpc` | Local Unix socket + tailnet TCP transport, JSON-RPC framing, and the peer link that multiplexes sessions over one peer connection | `viz-client`, `viz-server`, UI |
| `viz-git` | Git checkout, diff, branch, worktree, and watch operations via `git` CLI | Client/server/UI |
| `viz-platform` | Chat platform adapters (Discord via serenity): a bot owner's direct messages in | Client/server/UI |
| `viz-acp` | ACP harness subprocess supervision, protocol sessions, failure classification | Client/server/UI |
| `viz-draft-markdown` | Shared Markdown draft highlighting and editing (used identically by desktop and TUI) | Client/server/UI |
| `viz-server` | Durable SQLite state (`sqlx`), business rules, live task owners, peer routing | `viz-client`, UI |
| `viz-client` | Connection loop, reconnect/re-snapshot, replica fold, and every rule shared by >1 client | `viz-server`, UI |
| `viz-desktop` | Rune desktop app: design system (`theme`, `motion`, `keymap`, widgets, icons), transient UI state + view + widget controllers | `viz-server` |
| `viz-tui` | Ratatui terminal frontend (transient UI state + view) | `viz-server` |
| `viz` | Single binary: CLI, daemon entrypoint, desktop/TUI launch, `tests/arch.rs`, E2E/simulation tests | — |

Crate guides: [crates/viz-server/AGENTS.md](crates/viz-server/AGENTS.md) (migrations, sandboxes) · [crates/viz-desktop/AGENTS.md](crates/viz-desktop/AGENTS.md) (Rune UI, headless scenes) · [config.example.toml](config.example.toml).

## Core Design Invariants

**SQLite is the program; processes are disposable. Store as little state as possible — defer to `.git` and the ACP harness as source of truth whenever they already own it.**

1. **Facts are rows.** Anything a restart must not forget is committed in SQLite before it has an effect. Memory holds only open processes, sockets, and the channels that reach them.
2. **One owner per live thing (no shared mutexes).** Every live resource — a thread's ACP session and terminals, the thread supervisor, a peer link, a client connection, the SQLite writer, the delegation supervisor, the branch watcher, blob reconciliation — is owned by one task that others message. Never introduce `Arc<Mutex<_>>` or `Arc<RwLock<_>>` (enforced by `crates/viz/tests/arch.rs`).
3. **Intent, effect, outcome.** External effects (prompts, cancels, answers, git mutations, delegations, blob collection) commit an intent keyed by an existing ID, execute after commit, and commit an outcome. First commit wins; retrying after a crash is idempotent.
4. **Derive; never invalidate.** Compute values from rows (or from `.git` / ACP) on demand. Memoize only by immutable keys (revisions, content digests). Never keep a cache that requires invalidation.
5. **Changes come from commits.** The writer projects each transaction before commit and broadcasts its ordered batch in memory after commit. It pins subscriptions and their baseline between commits. Clients reconnect and take a fresh baseline on any gap or lag.
6. **Crash, restart, reboot, and upgrade are one event.** On startup, the server settles interrupted runs and queues continuations for runs the user did not stop. Graceful shutdown simply exits.
7. **Minimal owned state:**
   - **Projects** are focused: auto-generated UUID, `name`, and `path`. `.git` is the source of truth for worktrees and branches; ACP harnesses are the source of truth for session options and commands.
   - **Clients** (`viz-desktop`, `viz-tui`, CLI) are thin wrappers over `viz-client`; shared rules live in `viz-client`, shared presentation copy in `viz-transcript::present`, and server policy in `viz-server`.

## Invariant Hierarchy & Coding Rules

Push every invariant as high as possible:

1. **Rust types first:** Model states as data-carrying enums (discriminated unions) and validated newtypes parsed at boundaries; exhaustive `match` on owned enums; RAII guards (`Drop`) for process groups and cleanup; no `bool` flags or sentinel values standing in for enums. Prefer methods and associated functions on domain types over free functions wherever a clear receiver or owning type exists.
2. **SQLite constraints second:** `STRICT` tables, partial `UNIQUE` indexes for cardinality invariants, cross-column `CHECK` constraints, `BEFORE UPDATE` `RAISE(ABORT, ...)` triggers for illegal transitions, and compile-time typed `sqlx` queries.
3. **Mechanical lints & arch tests third:** Fix code, never silence lints; an `#[expect(..., reason = "...")]` must carry a concrete reason. No swallowed errors, no `unwrap`/`panic!`/`unreachable!` in place of types, no `#[rustfmt::skip]`.
4. **Anti-golf (readable beats short):** Simplicity comes from deleting concepts, layers, and duplication — never from compressing names, packing tuples, chaining obscure combinators, or stripping invariant doc comments.
5. **Pristine greenfield (active single-user development):** Change wire types, RPCs, CLI flags, and migrations directly — zero backwards-compatibility shims, zero legacy state/schema detectors or upgrade guards, zero `#[serde(alias = ...)]` for old names, and zero comments explaining what previous implementations or state formats used to do. Code and comments describe only the current design. Commit after each verified change with linear Conventional Commits (recording rationale and alternatives in the commit body).

## Verification

Run everything inside the Nix dev shell (`direnv exec . ...`):

```sh
just verify                # treefmt, unified workspace clippy, unused_crate_dependencies, arch + crate tests
just verify -p <crate>     # focused verification for one or more crates
just cov                   # LLVM source-based coverage via cargo-llvm-cov (`just cov-html`, `just cov-lcov`, `just cov-smoke`)
```

Before the final commit of a wave, also run `nix build .#viz` (`git add` new files first so the flake sees them). For manual daemon testing, always use `scripts/sandbox` (never touch the real daemon or `~/.local/state/viz`).

## Tests

Every test must earn its context cost.

1. **End-to-end black-box first:** Test everything E2E black-box as far as practical (`crates/viz/tests/`, driving the real binary/daemon and public interfaces with fixtures such as `crates/viz/tests/fixtures/echo_acp.py`, plus `insta` golden snapshots for headless desktop scenes). Cover each feature with focused scenarios proving user-visible guarantees (a turn settles once, a stop wins, history survives reconnect).
2. **Integration tests for everything else:** Where E2E black-box testing is impractical inside a non-binary crate (such as parsers, transcript folds, Markdown outline/editing, Git raw+patch cutoffs, wire round-trips, `proptest` invariants, or library-level simulations), test through the crate's public API in its `tests/` directory.
3. **Never write unit tests:** Do not add `#[cfg(test)]` modules or `#[test]` / `#[tokio::test]` functions inside `src/`. Never write tests that reach into private internals or restate implementations, constants, wording, defaults, or compiler guarantees. Delete them when found. If edge cases pile up, fix the data model so they cannot happen.
