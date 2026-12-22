# viz

A persistent terminal workspace for coding agents, for one person. All Blood. [PLAN.md](PLAN.md) has the design and what's next.

- Write Blood, not Rust in Blood's syntax. Read `blood guide list`, then `language`, `style`, `naming`, `effects`, `testing`,
  `concurrency` and `traps` before your first line.
- Look for a library before writing a helper: `blood map --sig 'std.*word*'`, `blood guide packages`. See [Already built](#already-built).
- Protocol and state logic does no I/O and is tested as plain values. Real processes, sockets and files sit in thin loops around it.
- `pkg/` holds libraries that know nothing about viz (`acp`, `discord`). `src/` is viz.
- A crash marks a running turn interrupted and the owner retries. Don't build recovery for anything rarer.
- Never touch `~/.local/state/viz` or a running viz.

## Dev loop

- `blood check`, then `blood test -k TEXT` for one test. `--show-output` prints what a passing test wrote to stderr.
- `tools/gate` before every commit; every line must say `ok`. `--deep` adds sanitizers, more seeds and the crash test; run it
  before merging anything with tasks, processes or storage in it.
- `tools/crash` kills a process mid-write 60 times and checks the database with stock SQLite.
- `unwired_export` is fine while a module waits to be used; the gate ignores it. Don't add a `blood-lint.json` to hide it.
- `unmarked_copy` surfaces one struct at a time, from the inside out. Fix and rerun until it stops.
- Suspicious of an easy `ok`? Check that the file was loaded: `blood map 'viz.name.*'` must list your functions.
- When you check something by hand twice, make it a tool here.

## Prove it

- Rules with states and orders go in a pure type, explored exhaustively with `verify`. `src/workspace/lane_tests.blood` is the
  pattern: the model's `step` calls the real functions, `check` pushes `verify.FailureId.invariant("state", .Custom(rule))`,
  and the test ends in `.try_explore(..).verdict.assert_proved()`.
- Plant a bug and assert the check catches it (`assert_violated()`). A check that has never failed proves nothing.
- Linear types for anything that must be released, `requires`/`ensures` for contracts, property tests for parsers,
  `Tasks.Deterministic` with `SimClock` for time and races.

## Already built

| Need | Use |
|---|---|
| Splitting a stream of JSON values | `std.json.Framer` |
| Backoff, jitter, retries, cron | `schedule`; time zones in `time` |
| Reading a repository | `git` (read-only; run the program for `worktree add` and `remove`) |
| Local server, live events, clients | `http` over a Unix socket: derived routes, `SseHub`, `HttpStream` (read, not yet tried here) |
| Terminal UI, Markdown, pickers, diffs, highlighting | `tui`, `md`, `fuzzy`, `diff`, `syntax` (read, not yet tried here) |
| Command line | `@derive(cli.Command)` |
| Secrets | `std.Redacted` |

## Pitfalls we hit

Blood 0.0.19. Delete an entry once an upgrade fixes it.

**Files and packages**
- A source file named `workspace.blood` or `package.blood` is taken for a manifest and silently skipped, errors and all.
- A second `main` in one package is refused with `unsupported generics`. Give it its own package, like `tools/crash-writer`.
- `hands 'x' the capability 'Clock' it may not reach`: `x` needs `caps` in its own `package.blood`, not only on the `Dep`.
- A direct dependency's capabilities go on its `Dep`; only indirect ones take a `Grant`.

**Language**
- `"$name"` interpolates in every ordinary string. Use `r#"..."#` for JSON and shell. There is no `+` on strings.
- `catch` arms name the whole error, `Error.Busy`, not `.Busy`. With several error types, name the others before a final `e =>`.
- Match arms on one line are separated by commas.
- A `priv` method stays in its file, and a `priv` type's methods can't be called from sibling files. Leave both bare to share
  them within the namespace.
- `Vec.pop`, `remove` and `swap_remove` can fail: they need `?` or `??`.
- A `Vec` of linear values needs `defer items.drain_with { move item => ... }`.
- `Bytes.consume` moves the rest of the buffer, so call it once per read, not once per line.
- `std.os.args()` leaves out the program name. Wall time is `std.sys.Clock.wall().ns`; there is no `println`.

**Tasks**
- `fork` only borrows, only `Shareable` values, and only from things that outlive the scope. Data made inside a loop can't
  enter a task: send it through a `Channel` the task already borrows.
- Bare channels and wakers can be captured. A linear struct wrapping them was refused.
- A `fork` body may raise at most one error type.
- `wait_any` polls every millisecond when a descriptor is in the list. `Poller.waker` wakes a poller with no polling.
- `IoChild` lends no descriptor, so a run reads its harness in 20 ms slices.

**SQLite**
- A correlated subquery needs an alias on its own table, or it fails with `Error.Usage`. `check` can't see this; test every query.
- `bm25()` and `rank` don't work. Order search results by time.
- `sql.migrate` doesn't understand `CREATE TRIGGER` bodies (read in its README).

**Toolchain**
- The compiler hashes its own executable, so patching it breaks the standard library. `nix/blood-bin.nix` runs the release
  untouched and sets `BLOOD_CC`; without that, another `clang` on `PATH` breaks linking.
