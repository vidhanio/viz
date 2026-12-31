# viz

Never touch `~/.local/state/viz` or a running viz. Use isolated test data and private temporary paths (`VIZ_STATE`, `VIZ_CONFIG`).
Do not write to `README.md` during the rebuild; keep [plan.md](plan.md) as the source of truth.

## Blood Workflow

- Follow the `$blood` skill (`~/.agents/skills/blood/SKILL.md`) and verify 0.0.27 details in `nix develop` with `blood guide <topic>` and `blood map --sig`.
- Commands live in [justfile](justfile): `just check`, `just lint`, `just test [pure|host|all|changed|PATH]`, `just build`, `just test-cli`, `just gate`.
- Finish every change with `just gate` (0 lint findings) and verify `nix build .#default --no-link` when changing manifests, lockfiles, or Nix files.

### Check Built-ins Before Writing Code

Before writing any reusable helper or subsystem, check both:
1. **Stdlib** (no manifest dep): `blood guide std`, `blood map --sig 'std.*<kw>*'`, and top-level `cli.*` / `bind.*`.
2. **Official packages**: `blood pkg search <kw>`, read the package README, and preview `blood pkg add <name> --dry-run`.

Use the matching stdlib/package instead of duplicating it:
- **Used now:** `cli` (`@derive(cli.Command)`, `cli.Value`, `cli.help`, `cli.complete`, `cli.render_error`), `bind.Pack`, `std.json` + `std.json.Framer`, `std.path`, `std.time`, `std.io`, `std.Redacted`, `config` (`@derive(config.Config)`), `sql` / `sql.sqlite` (`sql.migrate`), `jsonrpc`, `verify`.
- **Use by phase:** `cache` (2b warm sessions), `decimal` (2b tree costs), `std.url` (2c/2h), `image` + `std.mime` + `walk` (2d), `git` + `diff` + `walk` (2e), `schedule` + `time` (2f), `http` + `tls` + `ratelimit` (2h), `tar`/`zip` (2j), `log` + `std.Log` (2k), `tui`/`terminal`/`pty`/`vt`/`ui.*`/`md`/`syntax`/`fuzzy`/`ansi` (Phases 4–5).
- If you handroll something with material overlap, state why in the commit/report and keep it small.

## Architecture & Code Standards

Follow conventional Blood (Rust-like type safety, Switchblade/Bloodshot modularity and discipline):

1. **Parse, don't validate.** Never pass bare `str` or `u64` for meaningful domain values. Use distinct `Copy, Eq, Hash` newtypes (`Machine`, `StoreId`, `Project`, `Thread`, `SessionId`, `Operation`, `Revision`, `EntryPos`, `Cursor`, `Timestamp`, `PeerId`), `Option<T>` instead of magic `0`/`""` sentinels, exhaustive enums instead of magic strings, and `cli.Value` impls so CLI operands parse into domain types at the edge.
2. **Sans-I/O two-phase core.** `viz.contract`, `viz.server`, `viz.client`, `pkg/acp`, and `pkg/discord` stay `caps: []` with zero FFI and zero host services (enforced by [tools/lab/boundaries_tests.blood](tools/lab/boundaries_tests.blood)). All state transitions follow `decide`/`plan` (pure, version-checked, zero `State.clone()`) → persist → `commit`. Expose `view` borrows (`snapshot_view`) on read paths; never block pure decisions or transactions behind subprocess, Git, ACP, or network I/O.
3. **Strict relational SQLite.** Keep one persistent `sql.sqlite.Open` layer per locked runtime lifetime (`StoreLock` → `sql.sqlite.Open` → socket; teardown in reverse), `needs { sql.Db }`, `sql.migrate`, `STRICT` tables with `CHECK` constraints and partial unique indexes, FTS5 search, and real normalized columns—no JSON blobs for structured domain data.
4. **Cohesive modules.** Give each file one clear responsibility without hunting for artificial splits (keep genuinely cohesive state machines together; split only when distinct concerns collide). Prefer borrowing (`view`, `get_view`, `view_of`) and `move` over `.clone()`.
5. **Agent-native CLI.** Primary target/prompt positional; all modifiers/scopes/pagination as `--flags`; universal `--json`; stdout strictly data, stderr strictly diagnostics; server-assigned IDs only (no `--id`); `VIZ_THREAD` injected into ACP workers and parsed once at `app/main.blood` (auto-parent on `run`/`thread create`, default target on read-only `show`, explicit `THREAD` required on mutating/destructive commands).
6. **Prove invariants.** Use `verify.Model`/`Sut`/`ReachTracker`/`breaks` and `verify.property` for pure rules, deterministic replay in `tools/lab`, `sql.sqlite.Memory` + `std.sys.{MemFs,Clock.Fixed,Random.Fixed}` for fast adapter tests, and isolated real-process checks in `tools/lab/host_*_tests.blood` via `tools/lab/proc_harness.blood`.
