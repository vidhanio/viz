# viz

Never touch `~/.local/state/viz` or a running viz. Always use isolated temporary paths (`VIZ_STATE`, `VIZ_CONFIG`).
Do not write to `README.md` during the rebuild; keep [plan.md](plan.md) as the source of truth.

## Workflow

- Follow `$blood` (`~/.agents/skills/blood/SKILL.md`); verify 0.0.30 APIs in `nix develop` with `blood guide`, `blood map --sig`, and `blood pkg search`.
- Check Blood's stdlib and official packages before writing any helper or subsystem.
- Reference Blood codebases for idiomatic design and style: [switchblade](https://github.com/anomalyco/switchblade), [bleed](https://github.com/anomalyco/bleed), [crypt](https://github.com/anomalyco/crypt), [blood-p2p](https://github.com/anomalyco/blood-p2p), and [blood-sound](https://github.com/anomalyco/blood-sound).
- Commands live in [justfile](justfile). Finish every change with `just gate` (0 lint findings), plus `nix build .#default --no-link` when manifests, lockfiles, or Nix files change.

## How to Think About This Codebase

1. **Kill before you build.** Cut features whose complexity outpaces daily use (no live config reload, no speculative middleware/flags, no thin CLI wrappers around `git`, no tiny standalone packages). Enforce invariants by types and construction, never runtime middleware or heuristic filters; before abstracting duplicated code, ask whether it should exist at all. Existing tests are not sacred — if a test only defends an invented cap or cut feature, delete both.
2. **Single-user local tool — zero invented caps.** Keep only real external API/OS specs (Discord's 2000-char / 25 MiB / 10-file / 100-msg limits, reconnect backoff, Linux `sun_path`) or a true fixed-capacity ring; never invent `MAX_*` ceilings, `.Limit`/`.Capacity` rejections, `preflight` frame checks, per-tick throttles, or multi-tenant paranoia on local sockets, SQLite, ACP stdio, prompts, queues, diffs, blobs, or config files. Prevent cap/polling regressions by deleting error affordances (`.Limit`/`.Capacity`), behavioral tests, tiny structural `tools/guard.blood`, and phase-boundary cold reads — never regex theater.
3. **Zero allegiance while rebuilding.** Redesign protocols, schemas, or modules whenever the current shape is awkward.
4. **Blood superpowers FIRST (no slop-cannoning).** Push invariants into `linear` ownership tokens, `@sealed` validated types, `Copy, Eq, Hash` domain newtypes, `Option<T>` over sentinels, exhaustive enums, `requires` contracts, `cli.Value` parsers, and Blood 0.0.30 stdlib (`AtomicFile`, `var_non_empty`, `is_ascii_*`, `SecureMap`, `std.Log.Sim`, `std.test.wait_until`, `std.os.Fd.virtual`, `layer` fakes).
5. **Agents are autonomous CLI actors.** Bots and agents choose when and how to reply (to Discord and to other viz threads) via explicit CLI commands—never magic auto-forwarders or hop guardrails.
6. **Sans-I/O two-phase core.** `viz.core`, `pkg/acp`, and `pkg/discord` stay `caps: []` with zero FFI (enforced by Blood manifests and `blood check --frozen`). State changes follow pure `decide`/`plan` → persist → `commit`; never block pure decisions or transactions behind subprocess, Git, ACP, or network I/O.
7. **Strict relational SQLite.** One persistent `sql.sqlite.Open` layer per locked runtime lifetime (`StoreLock` → DB → socket; teardown in reverse), `STRICT` tables with real foreign keys, partial unique indexes, and `CHECK` constraints, plain SQLite substring search, and normalized columns—no JSON blobs for domain data.
8. **Cohesive modules & agent-native CLI.** Give each file a clear job; prefer `view` borrows and `move` over `.clone()`. Positional primary target/prompt, `--flags` for modifiers/scopes/pagination, universal `--json`, stdout strictly data / stderr strictly diagnostics, server-assigned IDs only, `VIZ_THREAD` parsed once at `src/cli/main.blood`.
9. **`verify` + real E2E — ban tautological unit tests.** Reach for `verify.Model`/`Spec.explore`/`Spec.conform`/`ReachTracker` and `verify.property` FIRST for stateful/protocol logic, paired with real E2E tests (`tools/lab/host_*_tests.blood`) asserting observable side effects; use `sql.sqlite.Memory` + `std.sys.{MemFs,Clock.Fixed,Random.Fixed}` for fast adapter checks, prevent regressions via deleted error affordances + behavioral tests + tiny structural `tools/guard.blood` + phase-boundary cold reads (never regex or fake-mutant theater), and strip tautological/echo unit tests instead of inflating test count.

## Taste: This, Not That

- **Refined `@sealed` types, not raw `str`/`u64` + hand-rolled codecs.** Define total `where` aliases (`LabelStr`, `PositiveU64`, `BlobDigestStr`, `MachineNameStr`) with `impl std.Show`, then `@sealed @derive(Eq, Ord, Hash, Show, bind.Pack, std.Json) @std.Json(transparent)` — never duplicate manual `impl Pack`/`impl Json` boilerplate.
- **`Owner.method` + inline 1-liners, not C-prefix free functions.** Hang behavior on its owning type (`fed.missed_names()`, `target.build_command()`) and delete trivial wrappers — never pile up `fed_*`, `ops_*`, `dr_*`, `catalog_*`, or `decide_*` prefixes.
- **Typed subcommands & wire enums, not cross-flag `refuse(...)`.** Model per-connector operations as typed CLI subcommands (`viz discord send|read|react`) and `@cli.Command(require: ...)` relations, with typed wire variants — never untyped string routing or manual cross-flag checks.
- **Unified nouns, not parallel splits.** Keep one canonical concept (`ThreadKind` unifying Lead/Bot, `ConnectorKind` + `connector_bindings`, `CurrencyCode`, `Target`, `Revision`) — never duplicate parallel types or tables for near-identical roles.
- **`Option<T>` / domain newtypes, not `""` sentinels or raw tuples.** Pass `Option<MachineName>`, `Target`, and `Revision` end-to-end — never `machine_label: str = ""`, `(project_id: Option<u64>, thread_id: u64)`, or raw `turn: u64`.
- **Real external specs only, not invented `MAX_*` caps.** Enforce Discord's real 2000-char / 25 MiB / 10-file / 100-msg limits and OS bounds in types — never invent local frame/queue/prompt/SQLite ceilings or `.Limit`/`.Capacity` error variants.
- **`verify` + fault-injecting E2E, not happy-path/echo tests.** Prove state machines with `verify.Model`/`Spec.explore`/`property` and crash/recovery with `SimDisk` + real subprocesses — never pad test counts with getter/constructor echoes.
