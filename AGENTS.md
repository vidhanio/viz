# viz

Never touch `~/.local/state/viz` or a running viz. Always use isolated temporary paths (`VIZ_STATE`, `VIZ_CONFIG`).
Do not write to `README.md` during the rebuild; keep [plan.md](plan.md) as the source of truth.

## Workflow

- Follow `$blood` (`~/.agents/skills/blood/SKILL.md`); verify 0.0.27 APIs in `nix develop` with `blood guide`, `blood map --sig`, and `blood pkg search`.
- Check Blood's stdlib and official packages before writing any helper or subsystem.
- Commands live in [justfile](justfile). Finish every change with `just gate` (0 lint findings), plus `nix build .#default --no-link` when manifests, lockfiles, or Nix files change.

## How to Think About This Codebase

1. **Subtract before adding.** Enforce invariants by types and construction, never runtime middleware or heuristic filters. Before abstracting or unifying duplicated code, ask whether it should exist at all.
2. **Zero allegiance while rebuilding.** Feel free to redesign protocols, schemas, or modules whenever the current shape is awkward.
3. **Parse, don't validate.** Use distinct `Copy, Eq, Hash` newtypes for domain IDs, `Option<T>` over `0`/`""` sentinels, exhaustive enums over magic strings, and `cli.Value` parsers at the CLI edge.
4. **Sans-I/O two-phase core.** `viz.contract`, `viz.server`, `viz.client`, `pkg/acp`, `pkg/discord`, and `pkg/systemd` stay `caps: []` with zero FFI (enforced by [tools/lab/boundaries_tests.blood](tools/lab/boundaries_tests.blood)). State changes follow pure `decide`/`plan` → persist → `commit`; never block pure decisions or transactions behind subprocess, Git, ACP, or network I/O.
5. **Strict relational SQLite.** One persistent `sql.sqlite.Open` layer per locked runtime lifetime (`StoreLock` → DB → socket; teardown in reverse), `STRICT` tables with real foreign keys and `CHECK` constraints, FTS5 search, and normalized columns—no JSON blobs for domain data.
6. **Cohesive modules, not artificial splits.** Give each file a clear job; keep cohesive state machines together rather than hunting for file splits. Prefer `view` borrows and `move` over `.clone()`.
7. **Agent-native CLI.** Positional primary target/prompt, `--flags` for modifiers/scopes/pagination, universal `--json`, stdout strictly data / stderr strictly diagnostics, server-assigned IDs only, `VIZ_THREAD` parsed once at `app/main.blood`.
8. **Prove invariants.** Prefer real E2E tests (`tools/lab/host_*_tests.blood`) and Blood `verify.Model`/`Spec`/`ReachTracker`/`breaks` + `verify.property` invariant proofs over tautological/echo unit tests; use `sql.sqlite.Memory` + `std.sys.{MemFs,Clock.Fixed,Random.Fixed}` for fast adapter checks and strip redundant unit tests instead of inflating test count.
