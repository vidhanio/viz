# AGENTS.md

viz is a single-user workspace for running ACP harnesses, reviewing work across Git checkouts, and delegating across environments. Each environment owns its SQLite state and connects to peers over SSH. Harnesses own model execution.

## Architecture

- **Binary.** `viz` is the only executable. It parses flags, loads logging, and calls `viz-server`, `viz-desktop`, and `viz-tui`, which are libraries; it also holds the one-shot client commands (`viz config`, `viz status`, `viz send`).
- **Server** owns durable workspace state and business rules, including threads, runs, tasks, projects, saved drafts, attachments, lifecycle, and canonical history. It validates commands, commits changes, and publishes authoritative results and updates.
- **Transport** (`viz-rpc`) is the one implementation of local and SSH connections, control and content channels, and typed requests. The server uses it to reach peers, so it never depends on client code.
- **Client library** (`viz-client`) is the one way clients use viz. It builds reconnect, subscriptions, and recovery on that transport and re-exports it, defines the pure read model for subscribers, and owns every rule more than one client needs: launch settings (`placement::LaunchSettings`), submitting a prompt once (`core::Submission`), thread watches (`core::WatchPhase`), draft sync, ranking, and attachment loading. A client keeps one disposable replica and rebuilds it from the server.
- **Transcript** (`viz-transcript`) folds entries into the transcript read model and owns shared client presentation text (`viz_transcript::present` for canonical tool-call labels, durations, work summaries, and status copy). It depends only on the protocol, so editing it rebuilds neither the client nor the server.
- **Desktop crates** are `viz-desktop-ui` (design system, Rune only) and `viz-desktop` (the app: screen state in `state`, views, actions, widget controllers).
- **TUI, desktop, and CLI** are wrappers around the client library: they translate user intent into its calls and present the results. They own only transient interaction state such as selection, focus, edits in progress, layout, and display preferences. When two of them would compute the same answer, the rule belongs in `viz-client` (or its wording in `viz_transcript::present`); server policy belongs in the server.
- **Protocol** defines shared wire types. Update the server, client, consumers, and generated schema together when changing the contract.

## Development

- Prefer direct, conventional Rust with clear ownership and narrow APIs. Use established crates for hard problems and workspace dependencies for shared versions. Improve existing surfaces, remove redundant code, and choose good defaults.
- Get the structure right instead of guarding a weak one. Model the domain in types so invalid states are unrepresentable, keep each rule in one place, and trust the invariants that types and transactions guarantee. Don't write defensive code: no checks for impossible states, fallback paths, just-in-case retries or clones, or swallowed errors. Add no knobs, traits, or abstractions without a present caller, and leave work that another component owns (harnesses, systemd, SQLite, `viz-rpc`) to it.
- Follow [the design](docs/design.md): facts are rows; every live thing (a process, a socket) has one owning task that others message; effects are committed intents keyed by existing ids; values are derived, not cached. No shared maps behind mutexes, no caches that need invalidating, no special recovery paths: if one seems necessary, the state is in the wrong place.
- Fix queries, I/O, and render work at the source. Memoize only by immutable input (a revision, a digest), so nothing ever needs invalidating.
- Change the implementation directly during active single-user development. The protocol iterates quickly too: change wire types, RPCs, and migrations freely when a feature needs them, without compatibility shims. Use doc comments to explain concrete invariants and failure modes.
- Commit after each completed change once verification passes, without waiting to be asked.
- Use linear Conventional Commits. Record the reasons and alternatives for substantive decisions in the commit body. Keep local configuration and secrets out of Git.

## Verification

Use the dev shell and run `treefmt --fail-on-change` and `cargo clippy --workspace --all-targets -- -D warnings`. A crate you simplify must also pass `scripts/clippy-strict -p <crate>`: exhaustive enum matches, no swallowed errors or panics in place of types, and low size and nesting thresholds. Fix the code, not the lint; an `#[expect]` needs a reason a reviewer would accept. Before the final commit, run `nix build .#viz` to check the packaged build; the flake only sees files Git tracks, so `git add` new files first. For manual runs, use `scripts/sandbox` (see [server guidance](crates/viz-server/AGENTS.md)); never test against the real daemon or its state. Use real harnesses for provider-specific behavior.

## Tests

Code is context: every test is read by the next person or agent changing the code, so a test has to earn its place the same way the code does.

- **End to end first.** The main suite is `crates/viz/tests/acp_smoke.rs`: real `viz` binaries against isolated temporary state, driven through `viz-client`, with the deterministic ACP fixture (`crates/viz/tests/fixtures/echo_acp.py`) standing in for a harness. Cover a feature with one scenario there that exercises its high-level behavior and the invariants a user relies on (a turn settles once, a stop wins, history survives a reconnect). Extend the fixture rather than mocking around it.
- **Unit tests only for real rules:** an invariant, a tricky decision, or a protocol across a process boundary, where a focused test is clearer than a scenario.
- **No tautologies.** Don't restate the implementation, a table, a constant, wording, or a default, and don't test what the type system already guarantees. Delete such tests when you find them.
- **No spirals.** Don't chase every edge case with another test or another guard. If edge cases pile up, the structure is wrong: fix the model so they cannot happen, and keep one test for the invariant that results.

See [server guidance](crates/viz-server/AGENTS.md) for migrations and protocol generation, [desktop guidance](crates/viz-desktop/AGENTS.md) for scene verification, and [config.example.toml](config.example.toml) for configuration.
