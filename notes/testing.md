# How viz is tested

Read this before writing or changing a test, or when the gate says something odd.

## Dev loop

- `blood check`, then `blood test -k TEXT` for one test. `--show-output` prints what a passing test wrote to stderr.
- `tools/gate` before every commit; every line must say `ok`. `--deep` adds sanitizers and more seeds; run it
  before merging anything with tasks, processes or storage in it.
- Anything a client can see gets a scenario in `src/daemon/memory_tests.blood` or `src/screen/world_tests.blood`: a whole viz in
  memory, a few milliseconds each, with a seed for who acts first.
- `src/daemon/serve_tests.blood` runs the real daemon in a test, in a second: its socket, signals, Git, database, and harnesses that are
  processes. What only the installed program can show, like being killed, is in the `installCheckPhase` of `nix/viz.nix`.
- `tools/tui --capture 140 34 C-p` prints a real terminal frame after sending keys to a private tmux session.
  Omit the keys for the initial frame. Set `ANSI=1` to inspect colours and `THEME=FILE` to try a theme.toml. Run `tools/tui` to explore by hand.
- `tools/gate --deep` also asks the real Discord if `.discord-test/` in the main checkout, which Git ignores, holds
  `ava.token`, `ben.token` and `channel` (or `DISCORD_TEST_DIR` names another place). It posts a few messages there. Otherwise it says `skip`.
- A new test goes in Blood. Shell is only for what needs real processes, and then as short as it can be.
- `src/daemon/ssh_tests.blood` has two installed vizzes talk through a private `sshd`, in thirteen seconds. It does nothing unless
  `VIZ_BUILT` names what `tools/build DIR` built, so it runs as the gate's `ssh` step, beside the other tests.
  `src/daemon/terminal_tests.blood` is the same for a real terminal, in a private `tmux`: the gate's `tui` step.
- Tests run one after another, on one core, and most of a simulated story's time goes into opening its database. So don't tell a story twice:
  a sweep over failures splits them among its eight seeds, as in `machines_tests.blood`, and keeps one database that
  `viz.store.wipe_for_tests` empties for each round. `--slowest 20` shows where the time goes.
- Merge tests only when they are about one behaviour: a failing name must say what broke. A test that waits for real wants `Clock.Test`,
  which works with real sockets too, as in `pkg/discord/connection_tests.blood`.
- `blood lint` exits non-zero whenever it finds anything, so never negate its exit code. Ours once passed for days that way.
- `unwired_export` is fine while a module waits to be used; the gate ignores it. Don't add a `blood-lint.json` to hide it.
- `unmarked_copy` surfaces one struct at a time, from the inside out. Fix and rerun until it stops.
- Suspicious of an easy `ok`? Check that the file was loaded: `blood map 'viz.name.*'` must list your functions.
- When you check something by hand twice, make it a test. A script in `tools/` is for a real terminal or a real `ssh`.
- `blood test` runs wait for each other, however many are started, so the gate's times for them include the wait.
- Blood refuses two builds of a workspace at once (`superseded by a newer owner`). `tools/build DIR` builds everything once;
  `BUILT=DIR` hands the result to `tools/tui`. Two agents need two worktrees.

## Tests by hand

- Unset inherited `VIZ_CONFIG` and `VIZ_THREAD` before testing. Give each test a private `VIZ_DIR`; `viz` on the `PATH` may be the installed Rust one.
- A test that takes `(seed: u64)` is a seeded test, the only kind `blood test --seeds N` runs; it runs once per seed.
- Under `--asan`, any test with real `PoolTasks` reports one 73,728-byte leak per worker. That is Blood's pool, which
  `tools/gate --deep` suppresses by name; it needs `llvm-symbolizer`.
- `nix develop` makes a `TMPDIR` of its own, and `blood test` long names in it: too long for the daemon's socket in `serve_tests`, where
  `serve` fails with `File name too long` and the client only sees `Down`. Run `nix develop -c env TMPDIR=/tmp tools/gate`.
- Try real agents outside `/tmp`: DeepSeek's sandbox hides it, and with it viz's socket and program.

## Fakes

Reach for one before a real process, socket or clock. None of them is Rust.

| Stand-in | Use it for |
|---|---|
| `acp.Script.new(version)` | The agent's side of ACP v2 or v1, as a pure value. The prompt says what it does: `ask`, `wait-cancel`, `hang`, `crash`, `brief`, `compact`, `shrink`, `plans`, `visit`, `run CMD`, `work CMD`. `pkg/acp/script.blood` has the whole list. What a prompt newly does goes there once, and both versions say it: `src/bridge/harness_tests.blood` holds them to the same story |
| `viz.daemon.InMemory(config, seed)` | A whole viz behind `viz.client.Daemon`: the real workspace, with scripts for harnesses, of ACP v1 if the command has `--v1`. Drive it with `sh("send $id hi")` or the real screen. Provide it twice over one database for a restart |
| `viz.daemon.Links.InMemory(machine, config, seed)` | Another machine's whole viz, with its own database and files, for an `InMemory` to be linked with. `Links.None` is no other machines. `src/daemon/machines_tests.blood` shows how |
| `viz.screen.Tty.Memory(pen)` | The clipboard and `$EDITOR`. The editor adds `pen` to what it is given, and fails when `pen` is empty |
| `viz.run.Scripted` | One turn in memory: the agent's words come late and cut anywhere, by seed. Tests use `either(seed)`, which is v1 for odd seeds |
| `viz.git.Git.Memory(dir)` | Repositories, worktrees and snapshots over `MemFs`. `src/git/effect_tests.blood` holds it and the real Git to one contract; extend that first |
| `tools/fake-agent` | The same script as a process, of v1 with `--v1`, for `tools/tui` and `src/daemon/ssh_tests.blood` |
| `discord.Town.Memory(scene)` | A Discord with people, bots, channels and breaking connections, behind `InMemory`'s bots. `src/daemon/discord_tests.blood` shows how. `pkg/discord/contract_tests.blood` holds it and the real one to the same promises; extend that first |
| `discord.Client.Memory` | REST calls against `http.StubRoute` values without a network, token or clock |
| `std.sim`, `std.tasks.Tasks.Deterministic`, `std.sys.MemFs`, `sql.sqlite.Memory`, `std.sys.Dns.Memory`, `*.Test`, `*.Fixed` | Clock, scheduler, files, database, names, processes, environment |

A failing seed prints a `blood test --replay` line that repeats it exactly.

## Prove it

- Rules with states and orders go in a pure type, explored exhaustively with `verify`. `src/workspace/lane_tests.blood` is the
  pattern: the model's `step` calls the real functions, `check` pushes `verify.FailureId.invariant("state", .Custom(rule))`,
  and the test ends in `.try_explore(..).verdict.assert_proved()`.
- Plant a bug and assert the check catches it (`assert_violated()`). A check that has never failed proves nothing.
- What must happen in the end is a `verify.Temporal` property: `lane_tests.blood` proves that whatever waits is sent or taken back.
- Linear types for anything that must be released, `requires`/`ensures` for contracts, property tests for parsers,
  `Tasks.Deterministic` with `SimClock` for time and races.
